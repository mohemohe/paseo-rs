//! One dispatcher per supervised plugin, retained across child restarts.
mod validation;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use paseo_protocol::{PluginNotificationOpen, PluginNotificationPayload};
use serde_json::{Value, json};

use crate::services::agent::AgentService;

const WINDOW: Duration = Duration::from_secs(60);
const SCOPE_COST: Duration = Duration::from_secs(6);
const AGENT_COST: Duration = Duration::from_secs(1);

// Both buckets take 60 seconds to refill. Track the time at which the
// bucket will be full, so fractional refills require no rounding.
#[derive(Default)]
struct Bucket {
    full_at: Option<Instant>,
}

impl Bucket {
    fn after_send(&self, now: Instant, cost: Duration) -> Option<Instant> {
        let full_at = self.full_at.unwrap_or(now).max(now) + cost;
        (full_at <= now + WINDOW).then_some(full_at)
    }
}

#[derive(Default)]
struct Scope {
    bucket: Bucket,
    keys: HashMap<String, Instant>,
}

#[derive(Default)]
struct Limits {
    scopes: HashMap<Option<String>, Scope>,
    agent_ceiling: Bucket,
}

impl Limits {
    fn admit(
        &mut self,
        agent: Option<String>,
        key: Option<String>,
        now: Instant,
    ) -> Result<(), &'static str> {
        self.scopes.retain(|_, scope| {
            scope.keys.retain(|_, expiry| *expiry > now);
            !scope.keys.is_empty() || scope.bucket.full_at.is_some_and(|time| time > now)
        });
        let scope = self.scopes.get(&agent);
        if let Some(key) = &key
            && scope.is_some_and(|s| s.keys.contains_key(key))
        {
            return Err("deduplicated");
        }
        let full_at = scope
            .map_or(Some(now + SCOPE_COST), |s| {
                s.bucket.after_send(now, SCOPE_COST)
            })
            .ok_or("rate_limited")?;
        if agent.is_some() {
            self.agent_ceiling.full_at = Some(
                self.agent_ceiling
                    .after_send(now, AGENT_COST)
                    .ok_or("rate_limited")?,
            );
        }
        let scope = self.scopes.entry(agent).or_default();
        scope.bucket.full_at = Some(full_at);
        if let Some(key) = key {
            scope.keys.insert(key, now + WINDOW);
        }
        Ok(())
    }

    /// The key of a notification that nobody got may be used again.
    fn forget(&mut self, agent: &Option<String>, key: Option<&str>) {
        if let (Some(scope), Some(key)) = (self.scopes.get_mut(agent), key) {
            scope.keys.remove(key);
        }
    }
}

#[derive(Default)]
pub(super) struct Dispatcher(Arc<Mutex<Limits>>);

impl Dispatcher {
    // Admit in host request order, then await delivery outside the supervisor loop.
    pub(super) fn dispatch(
        &self,
        service: Option<AgentService>,
        plugin_id: String,
        raw: Value,
    ) -> impl Future<Output = Result<Value, String>> + use<> {
        let limits = Arc::clone(&self.0);
        let prepared = validation::validate(raw).map(|input| {
            let agent = match &input.open {
                Some(PluginNotificationOpen::Agent { agent_id }) => Some(agent_id.clone()),
                _ => None,
            };
            let mut limits = limits.lock().expect("notification limits poisoned");
            let admission = limits.admit(agent.clone(), input.key.clone(), Instant::now());
            (admission, agent, input)
        });
        async move {
            let (admission, agent, input) = prepared?;
            if let Err(status) = admission {
                return Ok(json!({ "status": status }));
            }
            let service = service.ok_or("Plugin has no daemon connection")?;
            let notification_id = uuid::Uuid::new_v4().to_string();
            let delivered = service
                .deliver_plugin_notification(PluginNotificationPayload {
                    subscription_id: None,
                    server_id: None,
                    plugin_id,
                    notification_id: notification_id.clone(),
                    title: input.title,
                    body: input.body,
                    open: input.open,
                    data: input.data,
                    should_notify: false,
                })
                .await;
            if delivered != Ok(true) {
                let mut limits = limits.lock().expect("notification limits poisoned");
                limits.forget(&agent, input.key.as_deref());
            }
            Ok(if delivered? {
                json!({"status":"sent", "notificationId":notification_id})
            } else {
                json!({"status":"suppressed", "reason":"focused"})
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_refill_and_key_expiry() {
        let mut dispatcher = Limits::default();
        let now = Instant::now();
        let key = Some("key".to_owned());
        dispatcher.admit(None, key.clone(), now).unwrap();
        for _ in 1..10 {
            dispatcher.admit(None, None, now).unwrap();
        }
        assert_eq!(
            dispatcher.admit(None, key.clone(), now),
            Err("deduplicated")
        );
        assert_eq!(
            dispatcher.admit(None, None, now + Duration::from_millis(5999)),
            Err("rate_limited")
        );
        dispatcher.admit(None, None, now + SCOPE_COST).unwrap();
        dispatcher.admit(None, key, now + WINDOW).unwrap();
    }

    #[test]
    fn shared_ceiling_only_charges_agent_targets() {
        let mut dispatcher = Limits::default();
        let now = Instant::now();
        for id in 0..60 {
            dispatcher
                .admit(Some(id.to_string()), Some("key".into()), now)
                .unwrap();
        }
        assert_eq!(
            dispatcher.admit(Some("next".into()), None, now),
            Err("rate_limited")
        );
        assert_eq!(dispatcher.scopes.len(), 60);
        dispatcher.admit(None, None, now).unwrap();
        dispatcher
            .admit(Some("next".into()), None, now + AGENT_COST)
            .unwrap();
    }
}
