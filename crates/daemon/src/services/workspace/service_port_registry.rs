use super::{scripts::configured_port, service_port_allocator::Allocator};
use paseo_core::paseo_config::PaseoConfig;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, Weak},
};

// Reservations live exactly as long as the tentative or committed plan.
// Dropping a failed (or cancelled) build releases only its new reservations.
#[derive(Default)]
pub(super) struct Registry(Mutex<HashMap<u16, Weak<()>>>);

#[derive(Default, Clone)]
pub(super) struct Plan {
    pub ports: HashMap<String, u16>,
    pub running: HashSet<String>,
    policy: Option<paseo_core::config::ServicePortAllocation>,
    leases: HashMap<String, Arc<()>>,
}

impl Plan {
    pub fn release(&mut self, name: &str) {
        self.running.remove(name);
        self.ports.remove(name);
        self.leases.remove(name);
    }
}

pub(super) fn env_name(name: &str) -> String {
    name.to_uppercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("_")
}

impl Registry {
    async fn reserve(
        &self,
        a: &Allocator<'_>,
        name: &str,
        local: &HashSet<u16>,
    ) -> Result<(u16, Arc<()>), String> {
        for _ in 0..10 {
            let mut reserved = local.clone();
            {
                let mut owners = self.0.lock().unwrap();
                owners.retain(|_, owner| owner.strong_count() > 0);
                reserved.extend(owners.keys().copied());
            }
            let port = a.allocate(name, &reserved).await?;
            let mut owners = self.0.lock().unwrap();
            if local.contains(&port) || owners.get(&port).and_then(Weak::upgrade).is_some() {
                continue;
            }
            let lease = Arc::new(());
            owners.insert(port, Arc::downgrade(&lease));
            return Ok((port, lease));
        }
        Err(format!(
            "Could not allocate a unique port for service '{name}' after 10 attempts"
        ))
    }

    pub async fn plan(
        &self,
        mut plan: Plan,
        config: &PaseoConfig,
        a: &Allocator<'_>,
    ) -> Result<Plan, String> {
        let services: Vec<_> = config
            .script_order
            .iter()
            .filter(|name| config.scripts[*name].service)
            .collect();
        let mut names = HashMap::<String, Vec<&str>>::new();
        let mut keys = Vec::new();
        for name in &services {
            let key = env_name(name);
            let group = names.entry(key.clone()).or_default();
            if group.is_empty() {
                keys.push(key);
            }
            group.push(name);
        }
        let collisions = keys
            .into_iter()
            .filter(|key| names[key].len() > 1)
            .map(|key| {
                format!(
                    "Service env name collision for {key}: {}",
                    names[&key].join(", ")
                )
            })
            .collect::<Vec<_>>();
        if !collisions.is_empty() {
            return Err(collisions.join("; "));
        }
        // Keep live ports pinned. Reuse an idle dynamic reservation only if
        // the policy is unchanged and no explicit declaration takes its port.
        let mut reserved = HashSet::new();
        for &name in &services {
            if let Some(port) = configured_port(&config.scripts[name])
                && !reserved.insert(port)
            {
                return Err(format!("Service '{name}' has a duplicate port {port}"));
            }
        }
        for name in &plan.running {
            let port = plan.ports[name];
            if config
                .scripts
                .get(name)
                .filter(|c| c.service)
                .and_then(configured_port)
                != Some(port)
                && !reserved.insert(port)
            {
                return Err(format!("Service '{name}' has a duplicate port {port}"));
            }
        }
        plan.ports.retain(|name, port| {
            plan.running.contains(name)
                || (plan.policy.as_ref() == a.policy
                    && plan.leases.contains_key(name)
                    && config
                        .scripts
                        .get(name)
                        .is_some_and(|c| c.service && configured_port(c).is_none())
                    && reserved.insert(*port))
        });
        plan.leases.retain(|name, _| plan.ports.contains_key(name));
        plan.policy = a.policy.cloned();
        for &name in &services {
            if let Some(port) = configured_port(&config.scripts[name]) {
                plan.ports.entry(name.clone()).or_insert(port);
            }
        }
        for name in services {
            if !plan.ports.contains_key(name) {
                let (port, lease) = self.reserve(a, name, &reserved).await?;
                reserved.insert(port);
                plan.ports.insert(name.clone(), port);
                plan.leases.insert(name.clone(), lease);
            }
        }
        Ok(plan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paseo_core::config::ServicePortAllocation;

    fn single_port_allocator(policy: &ServicePortAllocation) -> Allocator<'_> {
        Allocator {
            available_port: Some(12345),
            policy: Some(policy),
            cwd: ".",
            workspace_id: "one",
            branch: "",
        }
    }

    fn single_port_policy() -> ServicePortAllocation {
        ServicePortAllocation {
            range: Some("12345-12345".into()),
            port_script: None,
        }
    }

    #[tokio::test]
    async fn dynamic_ownership_and_rollback() {
        let registry = Registry::default();
        let policy = single_port_policy();
        let a = single_port_allocator(&policy);
        let other = Allocator {
            workspace_id: "two",
            ..a
        };
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("paseo.json"),r#"{"scripts":{"a":{"command":"a","type":"service"},"b":{"command":"b","type":"service"}}}"#).unwrap();
        let config = paseo_core::paseo_config::load_paseo_config(dir.path())
            .unwrap()
            .unwrap();
        assert!(registry.plan(Plan::default(), &config, &a).await.is_err());
        let (_, lease) = registry
            .reserve(&other, "a", &HashSet::new())
            .await
            .unwrap();
        assert!(registry.reserve(&a, "a", &HashSet::new()).await.is_err());
        drop(lease);
        assert_eq!(
            registry.reserve(&a, "b", &HashSet::new()).await.unwrap().0,
            12345
        );
    }

    #[tokio::test]
    async fn cloned_plan_keeps_port_reserved_until_last_release() {
        let registry = Registry::default();
        let policy = single_port_policy();
        let a = single_port_allocator(&policy);
        let local = HashSet::new();
        let (port, lease) = registry.reserve(&a, "a", &local).await.unwrap();
        let mut plan = Plan::default();
        plan.ports.insert("a".into(), port);
        plan.leases.insert("a".into(), lease);
        let copy = plan.clone();
        plan.release("a");
        assert!(registry.reserve(&a, "b", &local).await.is_err());
        drop(copy);
        assert_eq!(registry.reserve(&a, "b", &local).await.unwrap().0, port);
    }

    #[test]
    fn service_env_names() {
        assert_eq!(env_name("--api... v2_"), "API_V2");
        assert_eq!(env_name("api-v2"), env_name("api v2"));
    }
}
