//! The single model-facing Bash tool. `unsandboxed: true` is a request, not a
//! permission: the gate still decides whether the host runner may be used.

use std::time::Duration;

use async_trait::async_trait;
use cait_core::{Tool, ToolContext, ToolError, ToolOutput, ToolSpec};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::Unsandboxed;

const DEFAULT_SECONDS: u64 = 120;
const MAX_SECONDS: u64 = 600;

pub(crate) struct Bash {
    sandboxed: cait_tools::Bash,
    unsandboxed: Option<Unsandboxed>,
}

impl Bash {
    pub(crate) fn new(sandboxed: cait_tools::Bash, unsandboxed: Option<Unsandboxed>) -> Self {
        Self {
            sandboxed,
            unsandboxed,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    command: String,
    timeout: Option<u64>,
    unsandboxed: Option<bool>,
}

impl Args {
    fn parse(value: &Value) -> Result<Self, ToolError> {
        let args =
            Self::deserialize(value).map_err(|error| ToolError::invalid(error.to_string()))?;
        if args.command.trim().is_empty() || args.command.contains('\0') {
            return Err(ToolError::invalid(
                "expected a nonempty command without NUL bytes",
            ));
        }
        if args
            .timeout
            .is_some_and(|seconds| !(1..=MAX_SECONDS).contains(&seconds))
        {
            return Err(ToolError::invalid(format!(
                "timeout must be 1 to {MAX_SECONDS} seconds"
            )));
        }
        Ok(args)
    }
}

#[async_trait]
impl Tool for Bash {
    fn spec(&self) -> ToolSpec {
        let mut properties = json!({
            "command": {
                "type": "string",
                "minLength": 1,
                "description": "Command to run"
            },
            "timeout": {
                "type": "integer",
                "description": "Time limit in seconds",
                "minimum": 1,
                "maximum": MAX_SECONDS,
                "default": DEFAULT_SECONDS
            }
        });
        let description = if self.unsandboxed.is_some() {
            properties["unsandboxed"] = json!({
                "type": "boolean",
                "description": "Request running the command outside the sandbox with the user's OS permissions. Approval is still required and can be denied.",
                "default": false
            });
            "Run Bash in the workspace sandbox without network access. Output is bounded. \
                Use read, write and edit for file contents. Set unsandboxed to true only when \
                the task requires host access; it requests execution outside the sandbox and \
                still needs approval. Never retry a denied command or bypass a restriction."
        } else {
            "Run Bash in the workspace sandbox without network access. Output is bounded. \
                Use read, write and edit for file contents."
        };
        ToolSpec {
            name: "bash".into(),
            description: description.into(),
            schema: json!({
                "type": "object",
                "properties": properties,
                "required": ["command"],
                "additionalProperties": false
            }),
        }
    }

    async fn execute(&self, value: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args = Args::parse(value)?;
        let seconds = args.timeout.unwrap_or(DEFAULT_SECONDS);
        if args.unsandboxed == Some(true) {
            let Some(unsandboxed) = &self.unsandboxed else {
                return Err(ToolError::Denied(
                    "unsandboxed execution is not available in this workspace".into(),
                ));
            };
            return unsandboxed
                .run(&args.command, Duration::from_secs(seconds), ctx)
                .await;
        }
        let mut request = json!({"command": args.command});
        if let Some(timeout) = args.timeout {
            request["timeout"] = json!(timeout);
        }
        self.sandboxed.execute(&request, ctx).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn tool(host: bool) -> (Bash, tempfile::TempDir) {
        let root = tempfile::tempdir().unwrap();
        let workspace = cait_tools::Workspace::new(root.path()).unwrap();
        let sandbox = cait_tools::Sandbox::new(workspace.path()).unwrap();
        let host = host.then(|| Unsandboxed::new(&workspace).unwrap());
        (Bash::new(cait_tools::Bash::new(sandbox), host), root)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unsandboxed_is_a_request_and_uses_the_host_when_available() {
        let (bash, _root) = tool(true);
        let spec = bash.spec();
        assert_eq!(spec.name, "bash");
        assert!(spec.schema["properties"].get("unsandboxed").is_some());
        assert!(spec.schema["properties"].get("workdir").is_none());
        assert!(spec.schema["properties"].get("max_output_bytes").is_none());
        let ctx = ToolContext::default();

        let result = bash
            .execute(&json!({"command":"printf confined"}), &ctx)
            .await
            .unwrap();
        assert_eq!(result.text, "confined");

        let inherited = std::env::var("PATH").unwrap();
        let result = bash
            .execute(
                &json!({"command":"printf '%s' \"$PATH\"", "unsandboxed": true}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(result.text, inherited);

        for invalid in [
            json!({"command":"true", "sandbox": false}),
            json!({"command":"true", "timeout": 0}),
            json!({"command":"true", "unsandboxed": "yes"}),
            json!({"command":"true", "unsandboxed": false, "extra": 1}),
        ] {
            assert!(bash.execute(&invalid, &ctx).await.is_err(), "{invalid}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unsandboxed_is_omitted_and_denied_without_host_access() {
        let (bash, _root) = tool(false);
        let spec = bash.spec();
        assert_eq!(spec.name, "bash");
        assert!(spec.schema["properties"].get("unsandboxed").is_none());
        let ctx = ToolContext::default();
        assert!(matches!(
            bash.execute(&json!({"command":"true", "unsandboxed": true}), &ctx)
                .await,
            Err(ToolError::Denied(_))
        ));
        assert_eq!(
            bash.execute(&json!({"command":"printf sandboxed"}), &ctx)
                .await
                .unwrap()
                .text,
            "sandboxed"
        );
    }
}
