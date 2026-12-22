use std::io::{self, BufRead, IsTerminal};

use cait_client::{Client, ProviderRegistration};
use clap::{Args, Subcommand};

#[derive(Subcommand)]
pub enum Action {
    #[command(about = "Fetch models.dev models and save a credential in the OS keychain")]
    Add(Add),
    #[command(about = "List registered providers and their model counts")]
    List,
    #[command(about = "List the available model IDs")]
    Models { provider: Option<String> },
}

#[derive(Args)]
pub struct Add {
    provider: String,
    #[arg(
        long,
        help = "Read one key from piped standard input",
        conflicts_with = "catalog_only"
    )]
    key_stdin: bool,
    #[arg(long, help = "Fetch models without supplying a credential")]
    catalog_only: bool,
}

impl Add {
    async fn registration(self) -> Result<ProviderRegistration, Box<dyn std::error::Error>> {
        let id = self.provider.trim().to_ascii_lowercase();
        if id.is_empty()
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        {
            return Err("invalid provider ID".into());
        }
        let mut registration = ProviderRegistration {
            id: id.clone(),
            api_key: None,
        };
        if id == "codex" {
            if self.key_stdin {
                return Err("codex uses browser sign-in; omit --key-stdin".into());
            }
            if !self.catalog_only {
                registration.api_key = Some(cait_server::codex::authorize().await?);
            }
        } else if !self.catalog_only {
            let secret = if self.key_stdin {
                if io::stdin().is_terminal() {
                    return Err("--key-stdin requires a pipe; omit it for a hidden prompt".into());
                }
                let mut line = String::new();
                io::stdin().lock().read_line(&mut line)?;
                line
            } else {
                rpassword::prompt_password("Provider API key: ")?
            };
            if secret.trim().is_empty() {
                return Err("empty API key".into());
            }
            registration.api_key = Some(secret.trim().to_owned());
        }
        Ok(registration)
    }
}

impl Action {
    pub async fn run(self, client: Client) -> Result<(), Box<dyn std::error::Error>> {
        match self {
            Self::Add(add) => {
                let provider = client.add_provider(add.registration().await?).await?;
                println!(
                    "{}: {} models registered",
                    provider.id,
                    provider.models.len()
                );
            }
            Self::List => {
                let providers = client.providers().await?;
                if providers.is_empty() {
                    println!("No providers yet. Use cait provider add <provider>.");
                }
                for provider in providers {
                    println!("{}\t{} models", provider.id, provider.models.len());
                }
            }
            Self::Models { provider } => {
                let mut found = false;
                for entry in client.providers().await? {
                    if provider.as_ref().is_some_and(|id| id != &entry.id) {
                        continue;
                    }
                    found = true;
                    for model in entry.models {
                        println!("{}\t{model}", entry.id);
                    }
                }
                if !found {
                    return Err("no matching provider registered".into());
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::Cli;
    use clap::Parser;

    #[test]
    fn provider_secrets_are_never_command_line_values() {
        for flags in [
            vec!["--key", "value"],
            vec!["--key-stdin", "--catalog-only"],
            vec!["--oauth"],
            vec!["--client-id", "public"],
        ] {
            assert!(
                Cli::try_parse_from(
                    ["cait", "provider", "add", "openai"]
                        .into_iter()
                        .chain(flags)
                )
                .is_err()
            );
        }
        assert!(Cli::try_parse_from(["cait", "provider", "add", "openai", "--key-stdin"]).is_ok());
        assert!(Cli::try_parse_from(["cait", "provider", "add", "codex"]).is_ok());
        assert!(
            Cli::try_parse_from(["cait", "provider", "add", "codex", "--catalog-only"]).is_ok()
        );
    }
}
