mod provider;

use std::io::{IsTerminal, Write};
use std::process::{Child, Command as Process, ExitCode, Stdio};
use std::time::{Duration, Instant};

use cait_core::{CompletionRequest, Delta, Model, Reasoning};
use cait_providers::{ProviderId, ProviderModel};
use clap::{Args, Parser, Subcommand};
use futures_util::StreamExt;

const START_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(25);

#[derive(Parser)]
#[command(name = "cait", version, about = "cait CLI")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Ask a model one thing and print the answer.
    Ask(AskArgs),
    #[command(about = "Chat with a persistent agent in the terminal")]
    Chat(ChatArgs),
    #[command(subcommand, about = "Manage server providers and models")]
    Provider(provider::Action),
    /// Manage the cait server.
    Server(ServerArgs),
}

#[derive(Args)]
struct ChatArgs {
    /// Open a new session, optionally prefilling the composer without sending.
    #[arg(short = 'n', long = "new", value_name = "PROMPT", num_args = 0..=1, default_missing_value = "")]
    new_session: Option<String>,
    #[arg(short, long)]
    provider: Option<String>,
    #[arg(short, long)]
    model: Option<String>,
    #[arg(short, long)]
    reasoning: Option<Reasoning>,
}

#[derive(Args)]
struct AskArgs {
    /// What to ask. Words are joined into one prompt.
    #[arg(required = true, num_args = 1..)]
    prompt: Vec<String>,
    /// Provider: deepseek, openai, codex (server only), mistral, openrouter, fireworks-ai.
    #[arg(short, long, default_value = "deepseek")]
    provider: ProviderId,
    /// Model name, when the provider's default is not the one wanted.
    #[arg(short, long)]
    model: Option<String>,
    /// How hard to think first: off, low, medium, high, max, or a token budget.
    #[arg(short, long)]
    reasoning: Option<Reasoning>,
    #[arg(
        long,
        help = "Use the running Cait server instead of local provider credentials"
    )]
    server: bool,
}

#[derive(Args)]
struct ServerArgs {
    #[command(subcommand)]
    command: ServerCommand,
}

#[derive(Subcommand)]
enum ServerCommand {
    /// Start the server in the background.
    Up,
    /// Stop the server.
    Down,
    /// Run the server in the foreground.
    Run,
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    match cli.command {
        Command::Ask(args) => ask(args),
        Command::Chat(args) => {
            if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
                return Err(
                    "chat requires an interactive terminal; use cait ask for scripts".into(),
                );
            }
            let client = local_client()?;
            tokio::runtime::Runtime::new()?.block_on(chat(client, args))
        }
        Command::Provider(action) => {
            let client = local_client()?;
            tokio::runtime::Runtime::new()?.block_on(action.run(client))
        }
        Command::Server(args) => match args.command {
            ServerCommand::Up => server_up(true),
            ServerCommand::Down => server_down(),
            ServerCommand::Run => server_run(),
        },
    }
}

fn local_client() -> Result<cait_client::Client, Box<dyn std::error::Error>> {
    let dir = cait_server::server::config_dir()?;
    let pid = cait_server::server::pid_path_in(&dir);
    if cait_server::pidfile::running_pid(&pid)?.is_none() {
        server_up(false)?;
    }
    Ok(cait_client::Client::local_in(dir)?)
}

async fn chat(
    client: cait_client::Client,
    args: ChatArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    let registry = client.providers().await?;
    let provider = args
        .provider
        .or_else(|| {
            registry
                .iter()
                .find(|entry| !entry.models.is_empty())
                .map(|entry| entry.id.clone())
        })
        .unwrap_or_else(|| "deepseek".into());
    if args.model.is_none()
        && registry
            .iter()
            .any(|p| p.id == provider && p.models.is_empty())
    {
        return Err(format!("no eligible agent models for {provider}; refresh with `cait provider add {provider} --catalog-only` or specify --model").into());
    }
    let model = select_model(&provider, args.model, &registry);
    let mut options = cait_client::SessionOptions::new(provider, model);
    options.reasoning = args.reasoning;
    cait_chat::run(client, options, args.new_session).await
}

fn select_model(
    provider: &str,
    explicit: Option<String>,
    registry: &[cait_client::ProviderInfo],
) -> String {
    if let Some(name) = explicit {
        return name;
    }
    let default = default_model(provider);
    let Some(entry) = registry.iter().find(|entry| entry.id == provider) else {
        return default.to_owned();
    };
    entry
        .models
        .iter()
        .find(|name| name.as_str() == default)
        .or_else(|| entry.models.first())
        .cloned()
        .unwrap_or_else(|| default.to_owned())
}

fn ask(args: AskArgs) -> Result<(), Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let model: Box<dyn Model> = if args.server {
        let client = local_client()?;
        let registry = if args.model.is_none() {
            runtime.block_on(client.providers())?
        } else {
            Vec::new()
        };
        let provider = args.provider.id().to_string();
        let name = select_model(&provider, args.model, &registry);
        Box::new(client.model(provider, name))
    } else {
        if args.provider == ProviderId::Codex {
            return Err("Codex needs --server and provider add codex".into());
        }
        let model_name = select_model(args.provider.id(), args.model, &[]);
        let provider = args.provider.config();
        Box::new(ProviderModel::new(provider, model_name)?)
    };
    let prompt = args.prompt.join(" ");
    // `ask` has no tools, no workspace and no history, so its system prompt is
    // the operator's `ask.md` or cait's own for exactly that kind of answer.
    let system = cait_server::prompt::ask(&cait_server::server::config_dir()?)?;
    let mut request = CompletionRequest::user(prompt);
    if !system.is_empty() {
        request = request.with_system(system);
    }
    if let Some(reasoning) = args.reasoning {
        request = request.with_reasoning(reasoning);
    }

    runtime.block_on(async {
        let mut stream = model.stream(&request).await?;
        let mut out = std::io::stdout();
        while let Some(delta) = stream.next().await {
            match delta? {
                Delta::Text { text } => {
                    out.write_all(text.as_bytes())?;
                    out.flush()?;
                }
                Delta::Reasoning { .. } => {}
                Delta::ToolCallStarted { name, .. } => eprintln!("\n[calls {name}]"),
                Delta::ToolCallArguments { .. } => {}
            }
        }
        let answer = stream.finish().await?;
        println!();
        if let Some(usage) = answer.usage {
            let thinking = usage
                .reasoning_tokens
                .map(|tokens| format!(", {tokens} thinking"))
                .unwrap_or_default();
            eprintln!(
                "{} tokens in, {} out{thinking}",
                usage.input_tokens, usage.output_tokens
            );
        }
        Ok::<(), Box<dyn std::error::Error>>(())
    })
}

/// The model a provider is worth reaching for when the caller does not say.
fn default_model(provider: &str) -> &'static str {
    provider
        .parse::<ProviderId>()
        .unwrap_or(ProviderId::DeepSeek)
        .implementation()
        .defaults()
        .model
}

fn server_run() -> Result<(), Box<dyn std::error::Error>> {
    cait_server::Server::load_or_init()?
        .with_configured_workspace()?
        .run()?;
    Ok(())
}

fn server_up(announce: bool) -> Result<(), Box<dyn std::error::Error>> {
    let server = cait_server::Server::load_or_init()?;
    let pid_path = server.pid_path();

    if let Some(pid) = cait_server::pidfile::running_pid(&pid_path)? {
        return Err(format!("server is already running (pid {pid})").into());
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut child = spawn_detached()?;

    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        if let Some(pid) = cait_server::pidfile::running_pid(&pid_path)?
            && pid == child.id()
            && let Ok(client) = cait_client::Client::local_in(server.config_dir())
            && runtime.block_on(async {
                matches!(
                    tokio::time::timeout(POLL_INTERVAL * 10, client.list()).await,
                    Ok(Ok(_))
                )
            })
        {
            if announce {
                println!("server is up (pid {pid})");
                println!("  config: {}", server.config_path().display());
                println!("  pidfile: {}", pid_path.display());
            }
            return Ok(());
        }

        if let Some(status) = child.try_wait()? {
            return Err(format!("server exited during startup ({status})").into());
        }

        if Instant::now() >= deadline {
            let _ = child.kill();
            return Err("timed out waiting for the server to start".into());
        }

        std::thread::sleep(POLL_INTERVAL);
    }
}

fn server_down() -> Result<(), Box<dyn std::error::Error>> {
    let pid_path = cait_server::server::pid_path_in(&cait_server::server::config_dir()?);

    match cait_server::pidfile::running_pid(&pid_path)? {
        Some(pid) => {
            cait_server::pidfile::stop(&pid_path, pid)?;
            println!("server is down (stopped pid {pid})");
        }
        None => println!("server is down"),
    }

    Ok(())
}

/// Spawn `cait server run` as a detached process, with no stdio and its own
/// session so it outlives the shell that started it.
fn spawn_detached() -> std::io::Result<Child> {
    let mut command = Process::new(std::env::current_exe()?);
    command
        .arg("server")
        .arg("run")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;

        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    command.spawn()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_completions_are_opt_in() {
        for (args, remote) in [
            (vec!["cait", "ask", "hello"], false),
            (vec!["cait", "ask", "--server", "hello"], true),
        ] {
            let Command::Ask(ask) = Cli::try_parse_from(args).unwrap().command else {
                panic!()
            };
            assert_eq!(ask.server, remote);
        }
    }

    #[test]
    fn chat_new_session_accepts_an_optional_prompt() {
        for (args, expected) in [
            (vec!["chat"], None),
            (vec!["chat", "-n", "-m", "example"], Some("")),
            (vec!["chat", "-n", "review this"], Some("review this")),
        ] {
            let cli = Cli::try_parse_from(std::iter::once("cait").chain(args)).unwrap();
            let Command::Chat(chat) = cli.command else {
                panic!();
            };
            assert_eq!(chat.new_session.as_deref(), expected);
        }
    }

    #[test]
    fn chat_accepts_direct_model_and_reasoning() {
        let cli = Cli::try_parse_from([
            "cait", "chat", "-p", "openai", "-m", "example", "-r", "high",
        ])
        .unwrap();
        let Command::Chat(chat) = cli.command else {
            panic!()
        };
        assert_eq!(chat.model.as_deref(), Some("example"));
        assert_eq!(chat.reasoning, Some(Reasoning::High));
    }

    #[test]
    fn explicit_models_win_over_catalog_defaults() {
        let registry = [cait_client::ProviderInfo {
            id: "deepseek".into(),
            models: vec!["deepseek-flash".into()],
            details: Default::default(),
        }];
        assert_eq!(select_model("deepseek", None, &registry), "deepseek-flash");
        assert_eq!(
            select_model("deepseek", Some("selected".into()), &registry),
            "selected"
        );
    }

    #[test]
    fn parses_server_up() {
        let cli = Cli::try_parse_from(["cait", "server", "up"]).unwrap();
        match cli.command {
            Command::Server(args) => {
                assert!(matches!(args.command, ServerCommand::Up));
            }
            _ => panic!("expected a server command"),
        }
    }

    #[test]
    fn parses_server_down() {
        let cli = Cli::try_parse_from(["cait", "server", "down"]).unwrap();
        match cli.command {
            Command::Server(args) => {
                assert!(matches!(args.command, ServerCommand::Down));
            }
            _ => panic!("expected a server command"),
        }
    }

    #[test]
    fn parses_server_run() {
        let cli = Cli::try_parse_from(["cait", "server", "run"]).unwrap();
        match cli.command {
            Command::Server(args) => {
                assert!(matches!(args.command, ServerCommand::Run));
            }
            _ => panic!("expected a server command"),
        }
    }
}
