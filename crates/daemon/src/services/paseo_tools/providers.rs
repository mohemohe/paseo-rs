use super::{
    ToolContext, ToolDefinition, ToolGroup, ToolOutput, ToolResult, ToolScope, parse_args,
};

use paseo_protocol::{ProviderDraftConfig, ProviderOptions, ProviderSnapshotEntry, ProviderStatus};
use serde::Deserialize;
use serde_json::{Value, json};

fn tool(
    name: &'static str,
    title: &'static str,
    description: &'static str,
    properties: Value,
    required: &[&str],
) -> ToolDefinition {
    let mut input_schema = json!({"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","properties":properties});
    if !required.is_empty() {
        input_schema["required"] = json!(required);
    }
    ToolDefinition {
        name,
        title: Some(title),
        description,
        agent_only: false,
        group: ToolGroup::Orchestration,
        input_schema,
    }
}

pub(super) fn definitions() -> Vec<ToolDefinition> {
    vec![
        tool(
            "list_providers",
            "List providers",
            "List configured agent providers, availability, and their modes.",
            json!({}),
            &[],
        ),
        tool(
            "list_models",
            "List models",
            "List models for an agent provider.",
            json!({"provider":{"type":"string"}}),
            &["provider"],
        ),
        tool(
            "list_profiles",
            "List agent profiles",
            concat!(
                "List agent profiles: named provider/model/mode bundles a human configured for specific ",
                "kinds of work. Read each profile's `notes` to pick the one that fits the task you're ",
                "delegating, then map it into create_agent (there is no `profile` parameter): ",
                "`provider` and `model` combined as `provider/model` go to `provider`, `modeId` to ",
                "`settings.modeId`, `thinkingOptionId` to `settings.thinkingOptionId`, `systemPrompt` ",
                "to `settings.systemPrompt`, and `options` to `settings.features`. ",
                "Returns an empty list if none are configured. When host usage reporting is enabled, ",
                "usage is keyed by report ID and matching profiles reference it in usageReportIds. ",
                "Factor usage, exhaustion, reset times and staleness into profile choice alongside notes."
            ),
            json!({}),
            &[],
        ),
        tool(
            "inspect_provider",
            "Inspect provider",
            "Inspect compact provider capabilities for orchestration, including modes and draft feature settings. Use list_models for the full model list.",
            json!({
                "provider":{"type":"string","minLength":1,"description":"Provider ID, optionally with a model ID (for example codex or codex/gpt-5.4)."},
                "cwd":{"type":"string","description":"Working directory used to resolve provider feature availability."},
                "settings":{"type":"object","additionalProperties":false,"description":"Draft provider settings used to compute available features.","properties":{
                    "modeId":{"type":"string","description":"Draft session mode ID."},
                    "model":{"type":"string","description":"Draft model ID."},
                    "thinkingOptionId":{"type":"string","description":"Draft thinking option ID."},
                    "features":{"type":"object","propertyNames":{"type":"string"},"additionalProperties":{},"description":"Draft provider feature values."}
                }}
            }),
            &["provider"],
        ),
    ]
}

fn summary(entry: ProviderSnapshotEntry, id_key: &str) -> Value {
    let mut value = json!({
        (id_key):entry.provider,
        "label":entry.label.as_ref().unwrap_or(&entry.provider),
        "description":entry.description.unwrap_or_default(),
        "enabled":entry.enabled.unwrap_or(true),
        "modes":entry.modes.unwrap_or_default(),
        "status":entry.status,
    });
    if entry.status == ProviderStatus::Ready {
        value["status"] = json!("available");
    }
    if let Some(error) = entry.error.filter(|e| !e.is_empty()) {
        value["error"] = json!(error);
    }
    value
}

#[derive(Deserialize)]
struct Inspect {
    provider: String,
    cwd: Option<String>,
    #[serde(default)]
    settings: Settings,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Settings {
    mode_id: Option<String>,
    model: Option<String>,
    thinking_option_id: Option<String>,
    features: Option<ProviderOptions>,
}

async fn inspect(ctx: &ToolContext, scope: &ToolScope, args: Inspect) -> Result<Value, String> {
    let (provider, inline) = match args.provider.trim().split_once('/') {
        Some((id, model)) if !model.trim().is_empty() => (id.trim(), Some(model.trim().to_owned())),
        Some(_) => {
            return Err(
                "provider must be provider or provider/model, for example codex/gpt-5.4".into(),
            );
        }
        None => (args.provider.trim(), None),
    };
    let draft = ProviderDraftConfig {
        provider: provider.to_owned(),
        cwd: scope.resolve_cwd(args.cwd.as_deref())?,
        model: args.settings.model.or(inline),
        mode_id: args.settings.mode_id,
        thinking_option_id: args.settings.thinking_option_id,
        provider_options: args.settings.features,
        feature_values: None,
    };
    let agent = ctx.agent()?;
    let entry = agent.provider_catalog(provider, Some(&draft.cwd)).await?;
    let mut result = summary(entry, "provider");
    result["selectedModel"] = json!(draft.model);
    result["features"] = json!(agent.draft_features(&draft).await?);
    Ok(result)
}

pub(super) async fn call(
    ctx: &ToolContext,
    scope: &ToolScope,
    name: &str,
    args: Value,
) -> Option<ToolResult> {
    match name {
        "list_providers" | "list_profiles" | "list_models" | "inspect_provider" => Some(
            execute(ctx, scope, name, args)
                .await
                .map(ToolOutput::structured),
        ),
        _ => None,
    }
}

async fn execute(
    ctx: &ToolContext,
    scope: &ToolScope,
    name: &str,
    args: Value,
) -> Result<Value, String> {
    if !args.is_object() {
        return Err("Expected tool arguments object".into());
    }
    match name {
        "list_providers" => {
            let providers: Vec<_> = ctx
                .agent()?
                .provider_entries()
                .await
                .into_iter()
                .map(|entry| summary(entry, "id"))
                .collect();
            Ok(json!({"providers":providers}))
        }
        "list_profiles" => {
            let mut profiles = ctx.config().agent_profiles().await;
            for profile in &mut profiles {
                if let Some(fields) = profile.as_object_mut() {
                    fields.remove("usageReportIds");
                    fields.remove("featureValues");
                }
            }
            Ok(json!({"profiles":profiles}))
        }
        "list_models" => {
            let provider = args["provider"].as_str().ok_or("provider is required")?;
            let caller = scope.resolved_caller()?;
            let cwd = caller.as_ref().map(|caller| caller.cwd.as_str());
            let entry = ctx.agent()?.provider_catalog(provider, cwd).await?;
            let mut models = entry.models.unwrap_or_default();
            models.retain(|model| model.is_selectable != Some(false));
            Ok(json!({"provider":provider,"models":models}))
        }
        "inspect_provider" => inspect(ctx, scope, parse_args(args)?).await,
        _ => unreachable!(),
    }
}
