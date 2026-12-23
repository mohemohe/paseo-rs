use super::{ToolContext, ToolDefinition, ToolGroup, ToolOutput, ToolResult, ToolScope};
use crate::services::plugin::{
    AgentLaunch, AgentOpenRequest, AgentOpening, AgentToolDescriptor, AgentToolResult,
    PluginAgentTools, PluginHookAgent, PluginService, SessionCapabilities,
};
use paseo_core::agent_storage::StoredAgentRecord;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, LazyLock, Weak},
};
use tokio::sync::Mutex;

type SessionSlot = Arc<Mutex<Option<Session>>>;

#[derive(Clone, Default)]
pub(in crate::services) struct Registry {
    service: Weak<PluginService>,
    sessions: Arc<Mutex<HashMap<String, SessionSlot>>>,
}

struct Session {
    facts: AgentOpenRequest,
    attachments: Vec<PluginAgentTools>,
    tools: Vec<Arc<PluginTool>>,
    /// What the running provider was launched with.
    launched: Option<Contract>,
}

/// What the plugins ask of a launch. A session runs with it until its provider starts again.
#[derive(PartialEq)]
struct Contract {
    launch: AgentLaunch,
    servers: BTreeMap<String, Value>,
    tools: Vec<(String, AgentToolDescriptor)>,
}

/// How to launch an agent once the plugins saw it.
#[derive(Default)]
pub(in crate::services) struct PluginLaunch {
    pub launch: AgentLaunch,
    /// The servers of the plugins, with the plugin each came from.
    servers: BTreeMap<String, (String, Value)>,
}

impl PluginLaunch {
    pub(in crate::services) fn without_plugins(record: &StoredAgentRecord) -> Self {
        Self {
            launch: AgentLaunch {
                env: record.launch_env.clone().unwrap_or_default(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// The plugins' MCP servers, for an agent created with the servers `saved` names.
    pub(in crate::services) fn mcp_servers(
        &self,
        saved: impl Fn(&str) -> bool,
    ) -> Result<impl Iterator<Item = (String, Value)>, String> {
        for (name, (plugin_id, _)) in &self.servers {
            let owner = if saved(name) {
                "agent saved configuration"
            } else if name == "paseo" {
                "Paseo internal MCP server"
            } else {
                continue;
            };
            return Err(format!(
                "MCP server '{name}' from plugin {plugin_id} collides with {owner}"
            ));
        }
        Ok(self
            .servers
            .iter()
            .map(|(name, (_, server))| (name.clone(), server.clone())))
    }

    /// The plugins' instructions as one text.
    pub(in crate::services) fn system_prompt(&self) -> Option<String> {
        let prompt = self
            .launch
            .append_system_prompt
            .iter()
            .map(|part| part.trim())
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        (!prompt.is_empty()).then_some(prompt)
    }
}

fn facts(
    record: &StoredAgentRecord,
    reason: &'static str,
    purpose: &'static str,
    capabilities: SessionCapabilities,
    launch: AgentLaunch,
) -> AgentOpenRequest {
    AgentOpenRequest {
        agent_id: record.id.clone(),
        workspace_id: record.workspace_id.clone(),
        provider: record.provider.clone(),
        cwd: record.cwd.clone(),
        reason,
        purpose,
        title: record.title.as_option().cloned(),
        background: record.background.unwrap_or_default(),
        labels: record.labels.clone(),
        metadata: record.metadata.clone(),
        capabilities,
        launch,
    }
}

impl Session {
    /// Fails with the first plugin that fails to open, unless `keep_going`.
    async fn sync(
        &mut self,
        service: &PluginService,
        providers: Vec<(String, u64)>,
        keep_going: bool,
    ) -> Result<(), String> {
        let mut old = std::mem::take(&mut self.attachments);
        let mut replayed = HashSet::new();
        let mut request = self.facts.clone();
        for (plugin_id, instance) in providers {
            if let Some(i) = old.iter().position(|p| {
                p.plugin_id == plugin_id && p.instance == instance && p.input == request.launch
            }) {
                let kept = old.swap_remove(i);
                request.launch = kept.opening.launch.clone();
                self.attachments.push(kept);
                continue;
            }
            if keep_going {
                replayed.insert(self.attachments.len());
            }
            let opened = service
                .open_agent_tools(&plugin_id, instance, &request)
                .await
                .map_err(|error| format!("Plugin {plugin_id} agent.open.before failed: {error}"));
            let input = request.launch.clone();
            let failed = opened.is_err();
            let opening = match opened {
                Err(error) if keep_going => {
                    eprintln!("{error}");
                    AgentOpening {
                        launch: input.clone(),
                        ..Default::default()
                    }
                }
                opened => opened?,
            };
            request.launch = opening.launch.clone();
            // Remember even empty or failed opens until the instance changes.
            self.attachments.push(PluginAgentTools {
                plugin_id,
                instance,
                input,
                opening,
                failed,
            });
        }
        if !replayed.is_empty() {
            self.drop_colliding_tools(&replayed);
        }
        let (tools, collisions) = merge(&self.attachments);
        if !keep_going && let Some(collision) = collisions.first() {
            return Err(collision.clone());
        }
        for collision in collisions {
            eprintln!("{collision}");
        }
        self.tools = tools;
        Ok(())
    }

    fn drop_colliding_tools(&mut self, replayed: &HashSet<usize>) {
        // A previous owner may itself have reloaded later in provider order.
        let owners: HashMap<_, _> = self
            .tools
            .iter()
            .map(|tool| (tool.definition.name.as_str(), tool.plugin_id.as_str()))
            .collect();
        let mut retained = HashMap::new();
        let mut taken = HashSet::new();
        for (i, plugin) in self.attachments.iter().enumerate() {
            for tool in &plugin.opening.tools {
                if owners.get(tool.name.as_str()).copied() == Some(plugin.plugin_id.as_str()) {
                    retained.insert(tool.name.clone(), plugin.plugin_id.clone());
                }
                if !replayed.contains(&i) {
                    taken.insert(tool.name.clone());
                }
            }
        }
        for (i, plugin) in self.attachments.iter_mut().enumerate() {
            if !replayed.contains(&i) {
                continue;
            }
            // It keeps no tools at all. The next launch reports the collision.
            let conflict = plugin.opening.tools.iter().find(|tool| {
                RESERVED.contains(tool.name.as_str())
                    || taken.contains(&tool.name)
                    || retained
                        .get(&tool.name)
                        .is_some_and(|owner| owner != &plugin.plugin_id)
            });
            if let Some(tool) = conflict {
                eprintln!(
                    "Refreshed plugin {} collides on agent tool {}",
                    plugin.plugin_id, tool.name
                );
                plugin.opening.tools.clear();
                plugin.failed = true;
            }
            taken.extend(plugin.opening.tools.iter().map(|tool| tool.name.clone()));
        }
    }

    fn contract(&self) -> Option<Contract> {
        let PluginLaunch { launch, servers } = self.launch().ok()?;
        let tools = self.attachments.iter().flat_map(|plugin| {
            let id = &plugin.plugin_id;
            let tools = plugin.opening.tools.iter();
            tools.map(move |tool| (id.clone(), tool.clone()))
        });
        Some(Contract {
            launch,
            servers: servers
                .into_iter()
                .map(|(name, (_, server))| (name, server))
                .collect(),
            tools: tools.collect(),
        })
    }

    /// What the opened plugins ask of the provider launch.
    fn launch(&self) -> Result<PluginLaunch, String> {
        let mut servers = BTreeMap::<String, (String, Value)>::new();
        for PluginAgentTools {
            plugin_id, opening, ..
        } in &self.attachments
        {
            for (name, server) in &opening.mcp_servers {
                if let Some((owner, _)) = servers.get(name) {
                    return Err(format!(
                        "Plugin {plugin_id} agent.open.before failed: MCP server {name} from plugin {plugin_id} collides with plugin {owner}"
                    ));
                }
                servers.insert(name.clone(), (plugin_id.clone(), server.clone()));
            }
        }
        let last = self.attachments.last();
        Ok(PluginLaunch {
            launch: last
                .map_or(&self.facts.launch, |last| &last.opening.launch)
                .clone(),
            servers,
        })
    }
}

impl Registry {
    pub(in crate::services) fn new(service: &Arc<PluginService>) -> Self {
        Self {
            service: Arc::downgrade(service),
            ..Default::default()
        }
    }

    pub(in crate::services) async fn open(
        &self,
        record: &StoredAgentRecord,
        reason: &'static str,
        capabilities: SessionCapabilities,
    ) -> Result<PluginLaunch, String> {
        let base = PluginLaunch::without_plugins(record);
        let Some(service) = self.service.upgrade() else {
            return Ok(base);
        };
        service.required_plugins_ready().await?;
        let slot = self
            .sessions
            .lock()
            .await
            .entry(record.id.clone())
            .or_default()
            .clone();
        let mut guard = slot.lock().await;
        let mut session = Session {
            facts: facts(record, reason, "interactive", capabilities, base.launch),
            attachments: vec![],
            tools: vec![],
            launched: None,
        };
        let opened = session
            .sync(&service, service.agent_tool_providers(), false)
            .await
            .and_then(|()| session.launch());
        match opened {
            Ok(launch) => {
                session.launched = session.contract();
                *guard = Some(session);
                Ok(launch)
            }
            Err(error) => {
                drop(guard);
                self.detach(&record.id).await;
                Err(error)
            }
        }
    }

    /// The environment that an agent's provider has, or would have, for reading what the
    /// provider stored.
    pub(in crate::services) async fn env(
        &self,
        record: &StoredAgentRecord,
        disabled_tools: Vec<String>,
    ) -> Result<BTreeMap<String, String>, String> {
        let base = PluginLaunch::without_plugins(record).launch;
        let Some(service) = self.service.upgrade() else {
            return Ok(base.env);
        };
        service.required_plugins_ready().await?;
        let slot = self
            .sessions
            .lock()
            .await
            .entry(record.id.clone())
            .or_default()
            .clone();
        let guard = slot.lock().await;
        if let Some(launched) = guard.as_ref().and_then(|session| session.launched.as_ref()) {
            return Ok(launched.launch.env.clone());
        }
        let providers = service.agent_tool_providers();
        if providers.is_empty() {
            return Ok(base.env);
        }
        let capabilities = SessionCapabilities {
            disabled_tools,
            ..Default::default()
        };
        // Upstream `resolveResumePurpose`: what can still run is opened to run.
        let archived = record.archived_at.as_option().is_some();
        let purpose = if archived || !std::path::Path::new(&record.cwd).exists() {
            "history"
        } else {
            "interactive"
        };
        let mut session = Session {
            facts: facts(record, "resume", purpose, capabilities, base),
            attachments: vec![],
            tools: vec![],
            launched: None,
        };
        let opened = session.sync(&service, providers, false).await;
        service.detach_agent_tools(&record.id).await;
        opened?;
        Ok(session.launch()?.launch.env)
    }

    pub(in crate::services) async fn detach(&self, id: &str) {
        let slot = self.sessions.lock().await.remove(id);
        if let Some(slot) = slot {
            *slot.lock().await = None;
        }
        if let Some(service) = self.service.upgrade() {
            service.detach_agent_tools(id).await;
        }
    }

    async fn ready(&self) -> Result<(), String> {
        match self.service.upgrade() {
            Some(service) => service.required_plugins_ready().await,
            None => Ok(()),
        }
    }

    /// Whether the plugins would launch the agent's provider differently now (upstream
    /// `SessionAttachments.refresh`).
    pub(in crate::services) async fn is_stale(&self, ctx: &ToolContext, id: &str) -> bool {
        if self.ready().await.is_err() || self.refresh(ctx, id).await.is_none() {
            return false;
        }
        let Some(slot) = self.sessions.lock().await.get(id).cloned() else {
            return false;
        };
        let guard = slot.lock().await;
        guard.as_ref().is_some_and(|session| {
            session.attachments.iter().any(|plugin| plugin.failed)
                || session.contract() != session.launched
        })
    }

    async fn refresh(&self, ctx: &ToolContext, id: &str) -> Option<Vec<Arc<PluginTool>>> {
        let service = self.service.upgrade()?;
        let slot = self.sessions.lock().await.get(id)?.clone();
        let mut guard = slot.lock().await;
        let session = guard.as_mut()?;
        let providers = service.agent_tool_providers();
        if !session
            .attachments
            .iter()
            .map(|p| (&p.plugin_id, p.instance))
            .eq(providers.iter().map(|(id, n)| (id, *n)))
        {
            if let Ok(Some(record)) = ctx.agent().ok()?.tool_record(id).await {
                let AgentOpenRequest {
                    capabilities,
                    launch,
                    ..
                } = session.facts.clone();
                session.facts = facts(&record, "refresh", "interactive", capabilities, launch);
            } else {
                session.facts.reason = "refresh";
            }
            // A running agent keeps going without the tools of a plugin that fails.
            let _ = session.sync(&service, providers, true).await;
        }
        Some(session.tools.clone())
    }
}

pub(super) struct PluginTool {
    pub definition: ToolDefinition<String>,
    plugin_id: String,
    instance: u64,
}

static RESERVED: LazyLock<HashSet<&str>> = LazyLock::new(|| {
    super::definitions(false)
        .into_iter()
        .map(|t| t.name)
        // Upstream built-ins without a Rust implementation still own their names.
        .chain(["speak"])
        .collect()
});

/// The tools to offer, and why the others are not.
fn merge(attachments: &[PluginAgentTools]) -> (Vec<Arc<PluginTool>>, Vec<String>) {
    let mut plugins = Vec::new();
    let mut collisions = Vec::new();
    let mut seen = HashMap::new();
    for plugin in attachments {
        let plugin_id = &plugin.plugin_id;
        for tool in plugin.opening.tools.iter().cloned() {
            let name = tool.name;
            if RESERVED.contains(name.as_str()) {
                collisions.push(format!(
                    "Agent tool {name} from plugin {plugin_id} collides with Paseo tool {name}"
                ));
            } else if let Some(owner) = seen.get(&name) {
                collisions.push(format!(
                    "Agent tool {name} from plugin {plugin_id} collides with plugin {owner}"
                ));
            } else {
                seen.insert(name.clone(), plugin_id);
                plugins.push(Arc::new(PluginTool {
                    definition: ToolDefinition {
                        name,
                        title: tool.title,
                        description: tool.description,
                        input_schema: tool.input_schema,
                        group: ToolGroup::Plugin,
                        agent_only: true,
                    },
                    plugin_id: plugin_id.clone(),
                    instance: plugin.instance,
                }));
            }
        }
    }
    (plugins, collisions)
}

pub(super) async fn catalog(
    ctx: &ToolContext,
    scope: &ToolScope,
) -> Result<(Vec<ToolDefinition>, Vec<Arc<PluginTool>>), String> {
    let mut plugins = match scope {
        ToolScope::Agent(caller) => {
            ctx.plugin_tools.ready().await?;
            ctx.plugin_tools
                .refresh(ctx, &caller.agent_id)
                .await
                .unwrap_or_default()
        }
        _ => Vec::new(),
    };
    let (builtins, disabled) = ctx.config().paseo_catalog(scope).await;
    plugins.retain(|tool| {
        disabled
            .as_ref()
            .is_some_and(|names| !names.contains(&tool.definition.name))
    });
    Ok((builtins, plugins))
}

impl PluginTool {
    pub(super) async fn call(&self, ctx: &ToolContext, id: &str, input: Value) -> ToolResult {
        let record = ctx
            .agent()?
            .tool_record(id)
            .await?
            .ok_or_else(|| format!("Agent is not live: {id}"))?;
        let agent = PluginHookAgent {
            id: record.id,
            workspace_id: record.workspace_id,
            parent_agent_id: record.labels.get("paseo.parent-agent-id").cloned(),
            provider: record.provider,
            cwd: record.cwd,
            title: record.title.as_option().cloned(),
            background: record.background.unwrap_or_default(),
            metadata: record.metadata,
        };
        let service = ctx.plugin_tools.service.upgrade().ok_or(super::SHUTDOWN)?;
        let AgentToolResult {
            text,
            structured_content,
            is_error,
        } = service
            .call_agent_tool(
                &self.plugin_id,
                self.instance,
                &agent,
                &self.definition.name,
                input,
            )
            .await?;
        let mut output = match (text, structured_content) {
            (None, Some(value)) => ToolOutput::structured(value),
            (text, value) => ToolOutput {
                content: text
                    .into_iter()
                    .map(|text| json!({"type":"text","text":text}))
                    .collect(),
                structured_content: value.unwrap_or_default(),
                is_error,
            },
        };
        output.is_error = is_error;
        Ok(output)
    }
}
