//! `shiioo brain …`: the office's brains from a run or a terminal
//! (`docs/design/brains.md`). Inside a run (`SHIIOO_SERVER_URL` set by the
//! worker) the request carries the run id, so the office takes the
//! repository from the run and the rules judge `brain.<op>`; from a
//! terminal it goes to the office with the owner's token and names the
//! repository with `--repo`.

use clap::{Args, Subcommand};
use serde_json::{Value, json};
use std::path::Path;
use std::process::ExitCode;

#[derive(Subcommand)]
pub enum BrainAction {
    /// The brains' context for the repository (what a new run is given).
    Context {
        #[command(flatten)]
        target: Target,
    },
    /// Search the brains.
    Find {
        #[command(flatten)]
        target: Target,
        #[arg(required = true)]
        words: Vec<String>,
    },
    /// Print one entry.
    Show {
        #[command(flatten)]
        target: Target,
        id: String,
    },
    /// Write an observation back to a brain.
    Capture {
        #[command(flatten)]
        target: Target,
        #[arg(required = true)]
        text: Vec<String>,
    },
}

#[derive(Args)]
pub struct Target {
    /// Ask this brain only (a `[[brains]]` name).
    #[arg(long)]
    brain: Option<String>,
    /// From a terminal: the repository (a `[repos]` label). Inside a run
    /// the run's own repository is used and this is refused.
    #[arg(long)]
    repo: Option<String>,
}

pub async fn command(
    data: &Path,
    server: &str,
    action: BrainAction,
) -> Result<ExitCode, Box<dyn std::error::Error>> {
    let (op, target, field) = match action {
        BrainAction::Context { target } => ("context", target, None),
        BrainAction::Find { target, words } => ("find", target, Some(("query", words.join(" ")))),
        BrainAction::Show { target, id } => ("show", target, Some(("id", id))),
        BrainAction::Capture { target, text } => {
            ("capture", target, Some(("text", text.join(" "))))
        }
    };
    let (base, token, run) = match (
        std::env::var("SHIIOO_SERVER_URL"),
        std::env::var("SHIIOO_API_TOKEN"),
        std::env::var("SHIIOO_RUN_ID"),
    ) {
        (Ok(url), Ok(token), Ok(run)) => (url, token, Some(run)),
        _ => (
            server.to_owned(),
            std::fs::read_to_string(data.join("api-token"))
                .map_err(|e| {
                    format!(
                        "{}: {e}; is the office here?",
                        data.join("api-token").display()
                    )
                })?
                .trim()
                .to_owned(),
            None,
        ),
    };
    if run.is_none() && target.repo.is_none() {
        return Err("outside a run, name the repository with --repo <label>".into());
    }
    let mut body = json!({ "run": run, "repo": target.repo, "brain": target.brain });
    if let Some((key, value)) = field {
        body[key] = Value::String(value);
    }
    let http = reqwest::Client::builder()
        // A capture waits for the owner if the rules ask.
        .timeout(std::time::Duration::from_secs(
            shiioo_runtime::harness::claude_code::HOOK_TIMEOUT_SECS + 60,
        ))
        .build()?;
    let response = http
        .post(format!("{}/v1/brain/{op}", base.trim_end_matches('/')))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await?;
    let status = response.status();
    let v: Value = response.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        eprintln!(
            "shiioo brain {op}: {}",
            v["detail"].as_str().unwrap_or(status.as_str())
        );
        return Ok(ExitCode::from(1));
    }
    let output = v["output"].as_str().unwrap_or_default();
    print!("{output}");
    if !output.ends_with('\n') {
        println!();
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    /// The `[[brains]]` examples in the config template, uncommented,
    /// are a valid configuration.
    #[test]
    fn the_template_examples_parse() {
        let lines: Vec<&str> = super::super::DEFAULT_CONFIG
            .lines()
            .skip_while(|l| *l != "# [[brains]]")
            .take_while(|l| !l.starts_with("# Roles"))
            .filter_map(|l| l.strip_prefix("# "))
            .collect();
        assert!(lines.len() > 10, "{lines:?}");
        #[derive(serde::Deserialize)]
        struct Section {
            brains: Vec<shiioo_api::BrainConfig>,
        }
        let section: Section = toml::from_str(&lines.join("\n")).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(section.brains.len(), 3);
        let brains =
            shiioo_api::Brains::from_config(&section.brains).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(brains.serving("anything").len(), 3);
    }
}
