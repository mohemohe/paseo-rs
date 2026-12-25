//! `paseo-rs hub run`: starts a manual trigger (upstream `commands/hub/run`).
use std::collections::HashSet;
use std::fs;

use clap::ArgMatches;
use serde_json::json;
use yaml_serde::Value as Yaml;

use super::api::{HubError, ManualRun, Organization, Problem, Trigger, is_name};
use super::deploy::current_dir;
use super::{Authority, print_rows, progress};
use crate::client::new_request_id;
use crate::commands::prompts::{Prompts, can_ask};
use crate::home::GlobalOptions;
use crate::output::CliError;

pub const DEFAULT_ACTOR: &str = "paseo-cli";

fn invalid_input(message: impl Into<String>) -> CliError {
    CliError::new("HUB_RUN_INPUT", message)
}

/// `name=value`. The Hub takes one string: leading pairs, then the prompt. A pair it does not
/// recognise becomes part of the prompt, so what it would misread is refused here.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Input {
    name: String,
    value: String,
}

impl Input {
    fn new(name: &str, value: &str) -> Result<Self, CliError> {
        if value.contains(char::is_whitespace) {
            return Err(invalid_input(format!(
                "Input \"{name}\" cannot contain spaces. Hub separates inputs by spaces; \
                 put free text in the prompt."
            )));
        }
        Ok(Self {
            name: name.to_owned(),
            value: value.to_owned(),
        })
    }

    fn parse(flag: &str) -> Result<Self, CliError> {
        let Some((name, value)) = flag.split_once('=').filter(|(name, _)| !name.is_empty()) else {
            let message = format!("--input expects name=value, got \"{flag}\".");
            return Err(invalid_input(message));
        };
        if !is_name(name) {
            return Err(invalid_input(format!(
                "Input names are lowercase letters, digits, \"-\" and \"_\", starting with a \
                 letter. Got \"{name}\"."
            )));
        }
        Self::new(name, value)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Text,
    Number,
    Boolean,
}

/// An input that a trigger declares.
#[derive(Debug, PartialEq)]
struct Declared {
    name: String,
    kind: Kind,
    required: bool,
    default: Option<String>,
    /// Without null, which cannot be sent.
    choices: Option<Vec<String>>,
}

impl Declared {
    fn read(name: &Yaml, input: &Yaml) -> Option<Self> {
        let kind = match input.get("type")?.as_str()? {
            "string" => Kind::Text,
            "number" => Kind::Number,
            "boolean" => Kind::Boolean,
            _ => return None,
        };
        let required = match input.get("required") {
            None => false,
            Some(required) => required.as_bool()?,
        };
        let default = match input.get("default") {
            None => None,
            Some(value) => Some(scalar(value)?),
        };
        let choices = match input.get("choices") {
            None => None,
            Some(choices) => {
                let choices = choices.as_sequence()?.iter();
                let choices = choices.filter(|choice| !choice.is_null());
                Some(choices.map(scalar).collect::<Option<_>>()?)
            }
        };
        Some(Self {
            name: name.as_str()?.to_owned(),
            kind,
            required,
            default,
            choices,
        })
    }

    /// The flag that sets it, and what else there is to know.
    fn describe(&self) -> (String, String) {
        let name = &self.name;
        let Some(choices) = &self.choices else {
            let value = match self.kind {
                Kind::Text => "text",
                Kind::Number => "number",
                Kind::Boolean => "true|false",
            };
            return (format!("-i {name}=<{value}>"), self.note());
        };
        if !choices.is_empty() {
            return (format!("-i {name}=<{}>", choices.join("|")), self.note());
        }
        let omit = match (&self.default, self.required) {
            (Some(_), _) => "omit to use default",
            (None, true) => "cannot be passed with --input",
            (None, false) => "omit this input",
        };
        (name.clone(), format!("only allows null ({omit})"))
    }

    fn note(&self) -> String {
        match &self.default {
            Some(default) => format!("default {default}"),
            None if self.required => "required".to_owned(),
            None => String::new(),
        }
    }

    fn ask(&self, prompts: &mut Prompts) -> Result<Input, CliError> {
        let boolean = || vec!["true".to_owned(), "false".to_owned()];
        let choices = self.choices.clone();
        let choices = choices.or_else(|| (self.kind == Kind::Boolean).then(boolean));
        let answer = match choices {
            Some(choices) if choices.is_empty() => {
                return Err(invalid_input(format!(
                    "Input \"{}\" only allows null, which cannot be passed with --input.",
                    self.name
                )));
            }
            Some(choices) => {
                let index = prompts.select(&self.name, &choices, None);
                index.map(|index| choices[index].clone())
            }
            None => prompts.text(&self.name, None, |value| self.invalid(value)),
        };
        Input::new(&self.name, &answer.ok_or_else(cancelled)?)
    }

    fn invalid(&self, value: &str) -> Option<String> {
        let reason = if value.is_empty() {
            "Required"
        } else if value.contains(char::is_whitespace) {
            "No spaces"
        } else if self.kind == Kind::Number && !is_number(value) {
            "Enter a number"
        } else {
            return None;
        };
        Some(reason.to_owned())
    }
}

/// Plain decimal notation.
fn is_number(value: &str) -> bool {
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let value = value.strip_prefix('-').unwrap_or(value);
    let (whole, fraction) = match value.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (value, None),
    };
    digits(whole) && (whole == "0" || !whole.starts_with('0')) && fraction.is_none_or(digits)
}

fn cancelled() -> CliError {
    CliError::new("HUB_RUN_CANCELLED", "Cancelled. Nothing was started.")
}

fn scalar(value: &Yaml) -> Option<String> {
    match value {
        Yaml::Null => Some("null".to_owned()),
        Yaml::Bool(value) => Some(value.to_string()),
        Yaml::Number(value) => Some(value.to_string()),
        Yaml::String(value) => Some(value.clone()),
        _ => None,
    }
}

#[derive(Debug)]
struct ManualTrigger {
    name: String,
    enabled: bool,
    /// Whether it can be started by hand.
    manual: bool,
    inputs: Vec<Declared>,
}

impl ManualTrigger {
    /// `None` if this version cannot read the trigger. The Hub still decides whether it runs.
    fn read(trigger: &Trigger) -> Option<Self> {
        let mut document: Yaml = yaml_serde::from_str(&trigger.yaml).ok()?;
        document.apply_merge().ok()?;
        let (manual, inputs) = if trigger.format == "legacy_multistep" {
            let trigger = document.get("legacy_multistep")?.get("trigger")?;
            (
                trigger.get("on")?.as_str()? == "manual.run",
                trigger.get("inputs"),
            )
        } else {
            let on = document.get("on")?.as_mapping()?;
            (on.contains_key("manual.run"), document.get("inputs"))
        };
        let inputs = match inputs {
            None => Vec::new(),
            Some(inputs) => {
                let inputs = inputs.as_mapping()?.iter();
                let inputs = inputs.map(|(name, input)| Declared::read(name, input));
                inputs.collect::<Option<_>>()?
            }
        };
        Some(Self {
            name: trigger.name.clone(),
            enabled: trigger.enabled,
            manual,
            inputs,
        })
    }

    fn runnable(&self) -> bool {
        self.enabled && self.manual
    }

    fn describe_inputs(&self) -> String {
        let name = &self.name;
        if self.inputs.is_empty() {
            return format!("Trigger \"{name}\" declares no inputs. Put free text in the prompt.");
        }
        let rows: Vec<_> = self.inputs.iter().map(Declared::describe).collect();
        let width = rows.iter().map(|(flag, _)| flag.chars().count()).max();
        let width = width.unwrap_or_default();
        let mut lines = vec![format!("Inputs of \"{name}\":")];
        lines.extend(rows.iter().map(|(flag, note)| {
            let line = format!("  {flag:width$}  {note}");
            line.trim_end().to_owned()
        }));
        lines.join("\n")
    }

    fn check(&self, inputs: &[Input]) -> Result<(), CliError> {
        let declared = |input: &&Input| self.inputs.iter().any(|own| own.name == input.name);
        match inputs.iter().find(|input| !declared(input)) {
            None => Ok(()),
            Some(Input { name, .. }) => {
                let message = format!("Trigger \"{}\" has no input \"{name}\".", self.name);
                Err(invalid_input(message).with_details(self.describe_inputs()))
            }
        }
    }

    /// The required inputs that neither `inputs` nor the start of `prompt` set.
    fn missing(&self, inputs: &[Input], prompt: &str) -> Vec<&Declared> {
        let mut set: HashSet<&str> = inputs.iter().map(|input| input.name.as_str()).collect();
        for token in prompt.split_whitespace() {
            let declared = token
                .split_once('=')
                .and_then(|(name, _)| self.inputs.iter().find(|input| input.name == name));
            let Some(declared) = declared else { break };
            set.insert(&declared.name);
        }
        let missing = |input: &&Declared| {
            input.required && input.default.is_none() && !set.contains(input.name.as_str())
        };
        self.inputs.iter().filter(missing).collect()
    }
}

/// The triggers of an organization, once they are needed.
struct Triggers<'a> {
    organization: Organization<'a>,
    /// `None` inside if the credential may only start them.
    listed: Option<Option<Vec<ManualTrigger>>>,
}

impl Triggers<'_> {
    async fn list(&mut self) -> Result<Option<&[ManualTrigger]>, HubError> {
        if self.listed.is_none() {
            let listed = match self.organization.triggers().await {
                Ok(triggers) => Some(triggers.iter().filter_map(ManualTrigger::read).collect()),
                Err(error) if status(&error) == Some(403) => None,
                Err(error) => return Err(explain_sign_in(error, self.organization.origin)),
            };
            self.listed = Some(listed);
        }
        Ok(self.listed.as_ref().and_then(|listed| listed.as_deref()))
    }

    /// For a hint, which must not replace the error that a person needs.
    async fn hint(&mut self) -> Option<&[ManualTrigger]> {
        self.list().await.ok().flatten()
    }
}

fn status(error: &HubError) -> Option<u16> {
    error.problem.as_ref().map(|problem| problem.status)
}

/// The names of what can be started, sorted.
fn runnable(triggers: &[ManualTrigger]) -> Vec<&str> {
    let runnable = triggers.iter().filter(|trigger| trigger.runnable());
    let mut names: Vec<_> = runnable.map(|trigger| trigger.name.as_str()).collect();
    names.sort_unstable();
    names
}

fn available(triggers: &[ManualTrigger]) -> String {
    let names = runnable(triggers);
    if names.is_empty() {
        "No manual triggers yet. Add `manual.run: {}` under `on` and deploy one.".to_owned()
    } else {
        format!("Manual triggers: {}", names.join(", "))
    }
}

pub async fn run(args: &ArgMatches, global: &GlobalOptions) -> Result<(), CliError> {
    let flags = args.get_many::<String>("input").into_iter().flatten();
    let mut inputs = flags
        .map(|flag| Input::parse(flag))
        .collect::<Result<Vec<_>, _>>()?;
    let prompt = read_prompt(args)?;
    let mut prompts = (can_ask(global) && !global.output.quiet).then(Prompts::terminal);
    let named = args.get_one::<String>("trigger");
    let required = || {
        CliError::new(
            "HUB_TRIGGER_REQUIRED",
            "Name the trigger to run: paseo-rs hub run <trigger>",
        )
    };
    if named.is_none() && prompts.is_none() {
        return Err(required());
    }
    let authority = Authority::resolve(args, global)?;
    let api_key = authority.credential()?;
    let origin = &authority.origin;
    let mut triggers = Triggers {
        organization: authority.organization(&api_key),
        listed: None,
    };
    let name = match (named, &mut prompts) {
        (Some(name), _) => name.clone(),
        (None, Some(prompts)) => {
            let listed = triggers.list().await?.ok_or_else(required)?;
            pick(listed, origin, prompts)?
        }
        (None, None) => return Err(required()),
    };
    let mut unchecked = None;
    if !inputs.is_empty() || prompts.is_some() {
        let listed = triggers.list().await?;
        match listed.map(|listed| listed.iter().find(|own| own.name == name)) {
            // One that cannot run gets the answer of the Hub, not questions.
            Some(Some(trigger)) if trigger.runnable() => {
                trigger.check(&inputs)?;
                if let Some(prompts) = &mut prompts {
                    for missing in trigger.missing(&inputs.clone(), &prompt) {
                        inputs.push(missing.ask(prompts)?);
                    }
                }
            }
            _ if inputs.is_empty() => {}
            Some(Some(_)) => {}
            Some(None) => unchecked = Some(format!("no readable organization trigger \"{name}\"")),
            None => {
                let why = "this credential cannot list triggers (configuration:validate)";
                unchecked = Some(why.to_owned());
            }
        }
    }

    progress(global, &format!("Running {name} on {origin}"));
    let own_key = args.get_one::<String>("delivery-key").cloned();
    let project = args.get_one::<String>("project");
    let actor = args.get_one::<String>("actor");
    let attempt = Attempt {
        trigger: &name,
        origin,
        project: project.map(String::as_str),
        key_from_caller: own_key.is_some(),
        delivery_key: own_key.unwrap_or_else(new_request_id),
    };
    let request = ManualRun {
        // Required, and ignored for the triggers of an organization.
        project_slug: attempt.project.unwrap_or("default"),
        trigger: &name,
        actor: actor.map_or(DEFAULT_ACTOR, String::as_str),
        delivery_key: &attempt.delivery_key,
        input: encode(&inputs, &prompt),
    };
    let started = match triggers.organization.run(&request).await {
        Ok(started) => started,
        Err(error) => return Err(attempt.explain(error, &mut triggers).await.into()),
    };
    // Not before the Hub accepted it: a failed run with --json leaves stderr to the error.
    if let Some(why) = unchecked {
        eprintln!("Input names were not checked: {why}.");
    }
    let row = json!({"deliveryKey": started.delivery_key,
        "providerEventReceiptId": started.provider_event_receipt_id,
        "triggerRunId": started.trigger_run_id,
        "configuredTriggerName": started.configured_trigger_name,
        "workflowStatus": started.workflow_status, "origin": origin});
    let columns = [
        ("TRIGGER", "configuredTriggerName"),
        ("RUN ID", "triggerRunId"),
        ("STATUS", "workflowStatus"),
        ("HUB", "origin"),
    ];
    print_rows(&row, "triggerRunId", &columns)
}

fn encode(inputs: &[Input], prompt: &str) -> String {
    let inputs = inputs
        .iter()
        .map(|Input { name, value }| format!("{name}={value}"));
    let prompt = Some(prompt.to_owned()).filter(|prompt| !prompt.is_empty());
    inputs.chain(prompt).collect::<Vec<_>>().join(" ")
}

fn read_prompt(args: &ArgMatches) -> Result<String, CliError> {
    let argument = args.get_one::<String>("prompt");
    let Some(file) = args.get_one::<String>("prompt-file") else {
        return Ok(argument.map_or_else(String::new, |prompt| prompt.trim().to_owned()));
    };
    if argument.is_some() {
        return Err(CliError::new(
            "HUB_RUN_PROMPT_CONFLICT",
            "Pass the prompt as a prompt argument or --prompt-file, not both.",
        ));
    }
    let path = current_dir()?.join(file);
    let text = fs::read(&path).map_err(|_| {
        CliError::new(
            "HUB_RUN_PROMPT_UNREADABLE",
            format!("Could not read the prompt file {}.", path.display()),
        )
    })?;
    Ok(String::from_utf8_lossy(&text).trim().to_owned())
}

fn pick(
    triggers: &[ManualTrigger],
    origin: &str,
    prompts: &mut Prompts,
) -> Result<String, CliError> {
    let names = runnable(triggers);
    if names.is_empty() {
        let message = format!("Nothing to run on {origin}.");
        let error = CliError::new("HUB_TRIGGER_NOT_FOUND", message);
        return Err(error.with_details(available(triggers)));
    }
    let index = prompts.select("Which trigger?", &names, None);
    Ok(names[index.ok_or_else(cancelled)?].to_owned())
}

struct Attempt<'a> {
    trigger: &'a str,
    origin: &'a str,
    project: Option<&'a str>,
    delivery_key: String,
    key_from_caller: bool,
}

impl Attempt<'_> {
    /// Adds what to do next to an error.
    async fn explain(&self, error: HubError, triggers: &mut Triggers<'_>) -> HubError {
        let status = status(&error);
        let problem = error.problem.as_ref();
        let code = problem.and_then(|problem| problem.code.as_deref());
        match code {
            // A Hub answers `project_not_found` for an unknown name without a `default` project.
            Some("trigger_not_found" | "project_not_found") if self.project.is_none() => {
                return self.explain_missing(error, triggers.hint().await);
            }
            Some("invalid_input") => {
                let listed = triggers.hint().await.into_iter().flatten();
                let mut listed = listed.filter(|trigger| trigger.name == self.trigger);
                let details = error.error.details.unwrap_or_default();
                let reasons = details.lines();
                let reasons = reasons.map(|line| line.strip_prefix("input: ").unwrap_or(line));
                let reasons: Vec<_> = reasons.collect();
                let mut message = error.error.message;
                if !reasons.is_empty() {
                    message = format!("{message}: {}", reasons.join("; "));
                }
                let mut explained = CliError::new("HUB_INVALID_INPUT", message);
                explained.details = listed.next().map(ManualTrigger::describe_inputs);
                return self.for_correction(HubError {
                    error: explained,
                    problem: error.problem,
                });
            }
            Some("actor_forbidden") => {
                let advice = "Pass --actor <name> with a name listed in the trigger's \
                    filters.from_users.";
                return self.for_correction(advise(error, advice));
            }
            _ => {}
        }
        if status == Some(401) {
            return explain_sign_in(error, self.origin);
        }
        // The Hub may have the request already. Only the same key makes a retry safe.
        if status.is_none_or(|status| status >= 500)
            || code == Some("dispatch_conflict")
            || error.error.code == "HUB_INVALID_RESPONSE"
        {
            let key = &self.delivery_key;
            let advice = format!(
                "If Hub received the request, retry with --delivery-key {key} to avoid starting \
                 it twice."
            );
            return advise(error, &advice);
        }
        error
    }

    /// A Hub keeps a request before it rejects it, and repeats the kept one for the same key.
    fn for_correction(&self, error: HubError) -> HubError {
        if self.key_from_caller {
            advise(
                error,
                "Send the corrected request with a new --delivery-key.",
            )
        } else {
            error
        }
    }

    fn explain_missing(&self, error: HubError, triggers: Option<&[ManualTrigger]>) -> HubError {
        let (name, origin) = (self.trigger, self.origin);
        let listed = triggers.unwrap_or_default();
        let (message, details) = match listed.iter().find(|trigger| trigger.name == name) {
            None => (
                format!("No manual trigger \"{name}\" on {origin}."),
                triggers.map(available),
            ),
            Some(trigger) if !trigger.enabled => (
                format!("Trigger \"{name}\" is disabled on {origin}."),
                Some("Enable it in Hub, then run it again.".to_owned()),
            ),
            Some(trigger) if !trigger.manual => (
                format!("Trigger \"{name}\" has no manual.run event on {origin}."),
                Some("Add `manual.run: {}` under `on` and deploy it.".to_owned()),
            ),
            Some(_) => return error,
        };
        let mut explained = CliError::new("HUB_TRIGGER_NOT_FOUND", message);
        explained.details = details;
        HubError {
            error: explained,
            problem: error.problem,
        }
    }
}

fn explain_sign_in(error: HubError, origin: &str) -> HubError {
    if !matches!(&error.problem, Some(Problem { status: 401, .. })) {
        return error;
    }
    let advice =
        format!("Run `paseo-rs hub login {origin}`, or check --api-key and PASEO_HUB_API_KEY.");
    advise(error, &advice)
}

fn advise(mut error: HubError, advice: &str) -> HubError {
    let details = error.error.details.take();
    let details = details.map_or_else(|| advice.to_owned(), |own| format!("{own}\n{advice}"));
    error.error.details = Some(details);
    error
}

#[cfg(test)]
mod tests {
    use super::*;

    type Outcome = Result<(), Box<dyn std::error::Error>>;

    fn trigger(format: &str, yaml: &str) -> Option<ManualTrigger> {
        ManualTrigger::read(&Trigger {
            name: "deploy".into(),
            enabled: true,
            format: format.into(),
            yaml: yaml.into(),
        })
    }

    const YAML: &str = "
base: &base { type: string, required: true }
on: { manual.run: {} }
inputs:
  where: { <<: *base, choices: [staging, 7, null] }
  count: { type: number, required: true }
  dry: { type: boolean, default: false }
  nothing: { type: string, choices: [null] }
";

    #[test]
    fn a_trigger_tells_its_inputs() -> Outcome {
        let trigger = trigger("single_run", YAML).ok_or("unreadable")?;
        assert!(trigger.runnable());
        assert_eq!(
            trigger.describe_inputs(),
            "Inputs of \"deploy\":\n  -i where=<staging|7>  required\n  -i count=<number>     required\n  \
             -i dry=<true|false>   default false\n  nothing               only allows null (omit this input)"
        );
        let input = |flag: &str| Input::parse(flag);
        let given = [input("where=staging")?];
        let missing = |inputs: &[Input], prompt: &str| {
            let missing = trigger.missing(inputs, prompt).into_iter();
            missing.map(|own| own.name.clone()).collect::<Vec<_>>()
        };
        assert_eq!(missing(&given, "please count=1"), ["count"]);
        assert_eq!(missing(&[], "where=7 count=1 ship it"), [""; 0]);
        trigger.check(&given)?;
        let unknown = trigger.check(&[input("who=me")?]).expect_err("unknown");
        assert_eq!(unknown.message, "Trigger \"deploy\" has no input \"who\".");
        let mut prompts = Prompts::answering("2\nmany\n-1.5\n");
        let mut asked = Vec::new();
        for missing in trigger.missing(&[], "") {
            asked.push(missing.ask(&mut prompts)?);
        }
        assert_eq!(encode(&asked, "ship it"), "where=7 count=-1.5 ship it");
        for flag in ["where", "=a", "Where=a", "where=a b"] {
            let refused = input(flag).expect_err(flag);
            assert_eq!(refused.code, "HUB_RUN_INPUT");
        }
        Ok(())
    }

    #[test]
    fn older_triggers_are_read_too() -> Outcome {
        let older = "legacy_multistep: { trigger: { on: github.issue, inputs: {} } }";
        let older = trigger("legacy_multistep", older).ok_or("unreadable")?;
        assert!(!older.manual);
        assert!(trigger("single_run", "on: [manual.run]").is_none());
        assert!(trigger("single_run", "on: {}\ninputs: { a: { type: date } }").is_none());
        Ok(())
    }
}
