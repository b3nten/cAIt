use cait_client::{Client, Command, Error, EventKind, IdleReason, Session, SessionOptions};
use cait_core::{CompletionRequest, Delta, Message, Model, Reasoning, Script, ScriptedModel};
use cait_server::{Config, Server, config::TitleModel};
use futures_util::StreamExt;
use std::{path::Path, sync::Arc, time::Duration};
use tokio::{task::JoinHandle, time::timeout};

async fn start(dir: &Path, model: Arc<ScriptedModel>) -> (Client, JoinHandle<()>) {
    Config {
        title_model: TitleModel::Disabled,
        ..Default::default()
    }
    .save(&dir.join(Config::FILE_NAME))
    .unwrap();
    let listener = Server::load_or_init_in(dir)
        .unwrap()
        .with_resolver(move |_, _| Ok(model.clone()))
        .bind()
        .await
        .unwrap();
    let client = Client::local_in(dir).unwrap();
    let task = tokio::spawn(async move { listener.serve().await.unwrap() });
    (client, task)
}

#[tokio::test]
async fn completion_preserves_request_stream_and_authoritative_message() {
    let dir = tempfile::tempdir().unwrap();
    let model = Arc::new(ScriptedModel::new(vec![Script {
        deltas: vec![Delta::reasoning("think"), Delta::text("draft")],
        message: Some(Message::assistant("final")),
        hangs: false,
    }]));
    let (client, task) = start(dir.path(), model.clone()).await;
    let remote = client.model("scripted", "scripted");
    let request = CompletionRequest::user("hi")
        .with_reasoning(Reasoning::High)
        .with_system("hello")
        .with_extra("example", serde_json::json!([1, 2]));
    let mut stream = remote.stream(&request).await.unwrap();
    assert_eq!(
        stream.next().await.unwrap().unwrap(),
        Delta::reasoning("think")
    );
    assert_eq!(stream.next().await.unwrap().unwrap(), Delta::text("draft"));
    assert_eq!(stream.finish().await.unwrap(), Message::assistant("final"));
    assert_eq!(model.requests(), vec![request.clone()]);
    assert!(remote.complete(&request).await.is_err());
    task.abort();
}

#[tokio::test]
async fn model_validation_resolves_without_completions_or_threads() {
    let dir = tempfile::tempdir().unwrap();
    let model = Arc::new(ScriptedModel::named("valid", vec![]));
    let resolved = model.clone();
    let listener = Server::load_or_init_in(dir.path())
        .unwrap()
        .with_resolver(move |provider, name| {
            if provider == "scripted" && name == "valid" {
                Ok(resolved.clone())
            } else {
                Err(cait_core::ModelError::BadModel {
                    model: name.into(),
                    message: format!("not registered for {provider}"),
                })
            }
        })
        .bind()
        .await
        .unwrap();
    let client = Client::new(listener.endpoint().clone());
    let task = tokio::spawn(listener.serve());

    client.validate_model("scripted", "valid").await.unwrap();
    assert!(matches!(
        client.validate_model("scripted", "missing").await,
        Err(Error::Server(message))
            if message.contains("missing") && message.contains("not registered for scripted")
    ));
    assert!(model.requests().is_empty());
    assert!(client.list().await.unwrap().is_empty());
    task.abort();
}

#[tokio::test]
async fn authentication_precedes_session_access() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::load_or_init_in(dir.path())
        .unwrap()
        .bind()
        .await
        .unwrap();
    let mut bad = server.endpoint().clone();
    bad.token.clear();
    let task = tokio::spawn(server.serve());
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let base = format!("http://127.0.0.1:{}", bad.port);
    let response = http
        .post(format!("{base}{}", cait_protocol::http::VALIDATE_MODEL))
        .header("content-type", "application/json")
        .body(r#"{"provider":"scripted","model":"valid"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
    let response = http
        .put(format!("{base}{}/1/title", cait_protocol::http::SESSIONS))
        .header("content-type", "application/json")
        .body(r#"{"title":"Unauthorized"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert!(matches!(
        Client::new(bad).list().await,
        Err(Error::Server(_))
    ));
    let client = Client::local_in(dir.path()).unwrap();
    assert!(client.list().await.unwrap().is_empty());
    assert!(matches!(
        client.attach(999.into()).await,
        Err(Error::Server(_))
    ));
    task.abort();
}

async fn turn(session: &mut Session, prompt: &str) {
    timeout(Duration::from_secs(5), async {
        session.say(prompt).await.unwrap();
        loop {
            let event = session.next().await.unwrap();
            assert_eq!(event.thread, session.id());
            match event.kind {
                EventKind::Idle {
                    reason: IdleReason::TurnComplete,
                } => break,
                EventKind::Failed { error } => panic!("{error}"),
                _ => (),
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn directory_workspaces_and_session_auto_approval_round_trip() {
    use cait_client::ServerEvent;

    let config = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (client, task) = start(config.path(), Arc::new(ScriptedModel::new(vec![]))).await;
    let workspace = client.create_workspace(dir.path()).await.unwrap();
    assert_eq!(
        workspace.directory,
        Some(dir.path().canonicalize().unwrap())
    );
    assert_eq!(
        client.create_workspace(dir.path().join(".")).await.unwrap(),
        workspace
    );
    assert!(matches!(
        client.create_workspace(".").await,
        Err(Error::Server(_))
    ));

    assert!(matches!(
        client.create_workspace(config.path()).await,
        Err(Error::Server(_))
    ));

    let session = client.create_session(workspace.id, "test").await.unwrap();
    assert!(!session.auto_approve);
    let mut live = client
        .create_thread(session.id, SessionOptions::new("scripted", "scripted"))
        .await
        .unwrap();
    for enabled in [true, false] {
        let updated = client.set_auto_approve(session.id, enabled).await.unwrap();
        assert_eq!(updated.auto_approve, enabled);
        let event = timeout(Duration::from_secs(5), live.next_event())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event, ServerEvent::SessionUpdated(updated.clone()));
        assert_eq!(client.sessions(workspace.id).await.unwrap(), [updated]);
    }
    task.abort();
}

#[tokio::test]
async fn renaming_a_session_notifies_live_threads_and_rejects_invalid_titles() {
    use cait_client::ServerEvent;

    let config = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (client, task) = start(config.path(), Arc::new(ScriptedModel::new(vec![]))).await;
    let workspace = client.create_workspace(dir.path()).await.unwrap();
    let session = client
        .create_session(workspace.id, "Original")
        .await
        .unwrap();
    let mut expected = client.set_auto_approve(session.id, true).await.unwrap();
    let mut live = client
        .create_thread(session.id, SessionOptions::new("scripted", "scripted"))
        .await
        .unwrap();

    expected.main_thread_id = Some(live.id());
    expected.title = "Review workspace".into();
    let updated = client.set_title(session.id, &expected.title).await.unwrap();
    assert_eq!(updated, expected);
    let event = timeout(Duration::from_secs(5), live.next_event())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event, ServerEvent::SessionUpdated(updated));

    for title in ["", "   ", "bad\ntitle", "bad\0title"] {
        assert!(matches!(
            client.set_title(session.id, title).await,
            Err(Error::Server(_))
        ));
    }
    assert_eq!(client.sessions(workspace.id).await.unwrap(), [expected]);
    task.abort();
}

#[tokio::test]
async fn sessions_reattach_live_and_resume_from_disk() {
    let dir = tempfile::tempdir().unwrap();
    let model = Arc::new(ScriptedModel::new(vec![
        Script::says("one"),
        Script::says("two"),
        Script::says("three"),
    ]));
    let (client, task) = start(dir.path(), model.clone()).await;
    let mut first = client
        .create(SessionOptions::new("scripted", "scripted"))
        .await
        .unwrap();
    let id = first.id();
    turn(&mut first, "a").await;
    drop(first);
    let mut second = client.attach(id).await.unwrap();
    assert_eq!(
        second.snapshot().messages(),
        [Message::user("a"), Message::assistant("one")]
    );
    turn(&mut second, "b").await;
    task.abort();
    let _ = task.await;
    let (client, task) = start(dir.path(), model.clone()).await;
    assert_eq!(client.list().await.unwrap(), [id]);
    let mut restored = client.attach(id).await.unwrap();
    assert_eq!(restored.snapshot().messages().len(), 4);
    turn(&mut restored, "c").await;
    assert_eq!(model.requests()[2].messages.len(), 5);
    restored.send(Command::Shutdown).await.unwrap();
    assert!(matches!(
        restored.next().await.unwrap().kind,
        EventKind::Idle {
            reason: IdleReason::Shutdown
        }
    ));
    task.abort();
}

#[tokio::test]
async fn manual_compaction_projects_status_and_resume_without_replacing_history() {
    let dir = tempfile::tempdir().unwrap();
    let instructions = "Keep the release date";
    let summary = "Release scheduled for June";
    let report = serde_json::json!({
        "summary": "Ready",
        "completed": [],
        "in_progress": [],
        "blockers": [],
        "next_steps": []
    });
    let model = Arc::new(ScriptedModel::new(vec![
        Script::says("The original answer is June"),
        Script::says(summary),
        Script::says(report.to_string()),
        Script::says("Resumed"),
    ]));
    let (client, task) = start(dir.path(), model.clone()).await;
    timeout(Duration::from_secs(8), async {
        let mut session = client
            .create(SessionOptions::new("scripted", "scripted"))
            .await
            .unwrap();
        let id = session.id();
        assert!(session.snapshot().checkpoint().is_none());
        turn(&mut session, "When is the release?").await;
        session.compact(instructions).await.unwrap();
        let started = session.next().await.unwrap().kind;
        let EventKind::CompactionStarted {
            id: compaction,
            automatic,
            instructions: started_instructions,
        } = started
        else {
            panic!("expected compaction start, got {started:?}");
        };
        assert!(!automatic);
        assert_eq!(started_instructions.as_deref(), Some(instructions));
        let checkpoint = match session.next().await.unwrap().kind {
            EventKind::CompactionEnded {
                id,
                outcome:
                    cait_client::CompactionOutcome::Completed {
                        summary: ended_summary,
                        covered_messages,
                        estimated_tokens,
                    },
            } => {
                assert_eq!(id, compaction);
                assert!(estimated_tokens > 0);
                cait_client::Checkpoint {
                    summary: ended_summary,
                    covered_messages,
                }
            }
            other => panic!("expected compaction, got {other:?}"),
        };
        assert_eq!(
            checkpoint,
            cait_client::Checkpoint {
                summary: summary.into(),
                covered_messages: 2,
            }
        );
        assert_eq!(client.status(id).await.unwrap().summary, "Ready");
        assert_eq!(
            session.next().await.unwrap().kind,
            EventKind::Idle {
                reason: IdleReason::AwaitingInput
            }
        );
        let requests = model.requests();
        let compact = &requests[1];
        assert!(compact.tools.is_empty());
        let transcript = compact.messages.last().unwrap().text();
        assert!(transcript.contains("When is the release?"));
        assert!(transcript.contains("The original answer is June"));
        assert!(transcript.contains(instructions));
        let status = &requests[2];
        assert_eq!(status.messages.len(), 2);
        assert!(status.messages[0].text().contains(summary));
        assert!(status.tools.is_empty());

        let live = client.attach(id).await.unwrap();
        let fork = client.fork_thread(id).await.unwrap();
        let copy = client.attach(fork.id).await.unwrap();
        assert_eq!(copy.snapshot().history, live.snapshot().history);
        assert_eq!(copy.snapshot().checkpoint(), live.snapshot().checkpoint());
        assert_eq!(fork.fork_point, 2);
        assert_eq!(live.snapshot().checkpoint(), Some(checkpoint));
        assert_eq!(
            live.snapshot().messages(),
            [
                Message::user("When is the release?"),
                Message::assistant("The original answer is June"),
            ]
        );
        task.abort();
        let _ = task.await;
        let (client, task) = start(dir.path(), model.clone()).await;
        let mut resumed = client.attach(id).await.unwrap();
        assert_eq!(resumed.snapshot(), live.snapshot());
        turn(&mut resumed, "Continue").await;
        let requests = model.requests();
        let follow_up = &requests[3];
        assert_eq!(follow_up.messages.len(), 2);
        assert_eq!(follow_up.messages[0], status.messages[0]);
        assert_eq!(follow_up.messages[1].text(), "Continue");
        let latest = client.attach(id).await.unwrap();
        assert_eq!(latest.snapshot().messages().len(), 4);
        assert_eq!(latest.snapshot().checkpoint(), live.snapshot().checkpoint());
        task.abort();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn attached_client_can_cancel_a_detached_turn() {
    let dir = tempfile::tempdir().unwrap();
    let model = Arc::new(ScriptedModel::new(vec![
        Script {
            deltas: vec![
                Delta::reasoning("think"),
                Delta::text("par"),
                Delta::text("tial"),
            ],
            message: None,
            hangs: true,
        },
        Script::says("after cancel"),
    ]));
    let (client, task) = start(dir.path(), model).await;
    timeout(Duration::from_secs(5), async {
        let mut first = client
            .create(SessionOptions::new("scripted", "scripted"))
            .await
            .unwrap();
        let id = first.id();
        first.say("start").await.unwrap();
        while !matches!(first.next().await.unwrap().kind, EventKind::Delta { delta } if delta == Delta::text("tial")) {}
        drop(first);
        let mut other = client.attach(id).await.unwrap();
        assert_eq!(other.snapshot().messages().len(), 1);
        for expected in [Delta::reasoning("think"), Delta::text("partial")] {
            assert!(matches!(other.next().await.unwrap().kind, EventKind::Delta { delta } if delta == expected));
        }
        other
            .send(Command::Cancel {
                scope: cait_client::CancelScope::Turn,
            })
            .await
            .unwrap();
        while !matches!(other.next().await.unwrap().kind, EventKind::Idle { .. }) {}
        turn(&mut other, "follow-up").await;
        let snapshot = client.attach(id).await.unwrap();
        assert_eq!(snapshot.snapshot().messages()[1].text(), "partial");
        assert_eq!(snapshot.snapshot().messages()[3].text(), "after cancel");
    })
    .await
    .unwrap();
    task.abort();
}

#[tokio::test]
async fn a_fork_can_replace_a_running_main_without_interrupting_it() {
    let dir = tempfile::tempdir().unwrap();
    let model = Arc::new(ScriptedModel::new(vec![
        Script::hanging("unfinished text"),
        Script::says("Because the input is empty"),
    ]));
    let (client, task) = start(dir.path(), model).await;
    timeout(Duration::from_secs(5), async {
        let session = client.create_session(1, "New").await.unwrap();
        let mut worker = client
            .create_thread(session.id, SessionOptions::new("mock", "model"))
            .await
            .unwrap();
        let original = worker.id();
        worker.say("Fix the parser").await.unwrap();
        while !matches!(worker.next().await.unwrap().kind, EventKind::Delta { .. }) {}
        let fork = client.fork_thread(original).await.unwrap();
        drop(worker);
        let mut questions = client.attach(fork.id).await.unwrap();
        assert_eq!(
            questions.snapshot().messages(),
            [Message::user("Fix the parser")]
        );
        turn(&mut questions, "Why is this failing?").await;
        assert!(client.delete_thread(original).await.is_err());
        assert!(client.delete_thread(fork.id).await.is_err());
        let promoted = client.promote_thread(fork.id).await.unwrap();
        assert_eq!(promoted.main_thread_id, Some(fork.id));
        assert_eq!(promoted.title, "Why is this failing");
        let mut worker = client.attach(original).await.unwrap();
        assert!(worker.active_at_attach());
        worker.send(Command::Shutdown).await.unwrap();
        while !matches!(
            worker.next().await.unwrap().kind,
            EventKind::Idle {
                reason: IdleReason::Shutdown
            }
        ) {}
        assert_eq!(client.delete_thread(original).await.unwrap(), promoted);
        let survivor = client.threads(session.id).await.unwrap().pop().unwrap();
        assert_eq!(survivor.parent_thread_id, None);
        assert_eq!(
            client
                .attach(fork.id)
                .await
                .unwrap()
                .snapshot()
                .messages()
                .len(),
            3
        );
        assert!(client.attach(original).await.is_err());
    })
    .await
    .unwrap();
    task.abort();
}

#[tokio::test]
async fn tool_round_is_replayable_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let call = cait_core::ToolCall::new("t", "unknown", serde_json::json!({}));
    let model = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![call]),
        Script::says("done"),
    ]));
    let (client, task) = start(dir.path(), model.clone()).await;
    let mut session = client
        .create(SessionOptions::new("scripted", "scripted"))
        .await
        .unwrap();
    turn(&mut session, "run").await;
    task.abort();
    let _ = task.await;
    let (client, task) = start(dir.path(), model).await;
    let restored = client.attach(session.id()).await.unwrap();
    let history = restored.snapshot().messages();
    cait_core::check(&history).unwrap();
    assert_eq!(history[2].tool_results().next().unwrap().id, "t");
    assert_eq!(history[3].text(), "done");
    task.abort();
}

#[tokio::test]
async fn large_records_survive_live_delivery_and_snapshot_replay() {
    let dir = tempfile::tempdir().unwrap();
    let length = cait_protocol::MAX_FRAME + 1;
    let model = Arc::new(ScriptedModel::new(vec![Script {
        deltas: vec![],
        message: Some(Message::assistant("x".repeat(length))),
        hangs: false,
    }]));
    let (client, task) = start(dir.path(), model).await;
    let mut thread = client
        .create(SessionOptions::new("scripted", "large"))
        .await
        .unwrap();
    timeout(Duration::from_secs(30), async {
        thread.say("large").await.unwrap();
        let mut delivered = false;
        loop {
            match thread.next().await.unwrap().kind {
                EventKind::Committed { content } if content.role == cait_core::Role::Assistant => {
                    assert_eq!(content.text().len(), length);
                    delivered = true;
                }
                EventKind::Idle {
                    reason: IdleReason::TurnComplete,
                } => break,
                EventKind::Failed { error } => panic!("{error}"),
                _ => (),
            }
        }
        assert!(delivered);
        let restored = client.attach(thread.id()).await.unwrap();
        let messages = restored.snapshot().messages();
        assert_eq!(messages[0].text(), "large");
        assert_eq!(messages[1].text().len(), length);
    })
    .await
    .unwrap();
    task.abort();
}

#[tokio::test]
async fn one_proof_authorizes_only_one_request_on_its_original_connection() {
    use cait_protocol::http::{AUTH, CHALLENGE, Handshake, LIVE, PROOF, THREADS};
    use reqwest::StatusCode;

    let dir = tempfile::tempdir().unwrap();
    let listener = Server::load_or_init_in(dir.path())
        .unwrap()
        .bind()
        .await
        .unwrap();
    let endpoint = listener.endpoint().clone();
    let base = format!("http://127.0.0.1:{}", endpoint.port);
    let task = tokio::spawn(listener.serve());
    let client = || {
        reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .http1_only()
            .build()
            .unwrap()
    };
    let first = client();
    let second = client();
    let nonce = "c".repeat(64);
    let legacy = first
        .get(format!("{base}/v2/auth"))
        .header(CHALLENGE, &nonce)
        .send()
        .await
        .unwrap();
    assert!(!legacy.status().is_success());
    assert!(!legacy.headers().contains_key(PROOF));
    let hello = first
        .get(format!("{base}{AUTH}"))
        .header(CHALLENGE, &nonce)
        .send()
        .await
        .unwrap();
    assert_eq!(hello.status(), StatusCode::NO_CONTENT);
    let proof = Handshake::new(
        &endpoint,
        &nonce,
        hello.headers()[CHALLENGE].to_str().unwrap(),
    )
    .unwrap();
    assert_eq!(hello.headers()[PROOF], proof.server);
    drop(hello);
    let get = |connection: &reqwest::Client, path: &str| {
        connection
            .get(format!("{base}{path}"))
            .header("authorization", &proof.client)
            .send()
    };
    assert_eq!(
        get(&second, LIVE).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let accepted = get(&first, THREADS).await.unwrap();
    assert_eq!(accepted.status(), StatusCode::OK);
    assert_eq!(accepted.bytes().await.unwrap().as_ref(), b"[]");
    assert_eq!(
        get(&first, THREADS).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    task.abort();
}

#[tokio::test]
async fn provider_validation_never_echoes_a_key() {
    let dir = tempfile::tempdir().unwrap();
    let (client, task) = start(dir.path(), Arc::new(ScriptedModel::new(vec![]))).await;
    assert!(client.providers().await.unwrap().is_empty());
    let error = client
        .add_provider(cait_client::ProviderRegistration {
            id: cait_client::ProviderId::Codex,
            api_key: Some("do-not-display".into()),
        })
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Server(_)));
    assert!(!error.to_string().contains("do-not-display"));
    task.abort();
}

#[tokio::test]
async fn dropping_a_completion_cancels_an_upstream_waiting_for_its_first_token() {
    struct Waiting {
        spec: cait_core::ModelSpec,
        started: tokio::sync::Notify,
        active: Arc<tokio::sync::Mutex<()>>,
    }

    #[async_trait::async_trait]
    impl Model for Waiting {
        fn spec(&self) -> &cait_core::ModelSpec {
            &self.spec
        }

        async fn stream(
            &self,
            _: &CompletionRequest,
        ) -> cait_core::Result<cait_core::CompletionStream> {
            let _active = self.active.lock().await;
            self.started.notify_one();
            std::future::pending().await
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let model = Arc::new(Waiting {
        spec: cait_core::ModelSpec::new("waiting", "test"),
        started: tokio::sync::Notify::new(),
        active: Arc::default(),
    });
    let provider = model.clone();
    let listener = Server::load_or_init_in(dir.path())
        .unwrap()
        .with_resolver(move |_, _| Ok(provider.clone()))
        .bind()
        .await
        .unwrap();
    let client = Client::new(listener.endpoint().clone());
    let task = tokio::spawn(listener.serve());
    timeout(Duration::from_secs(5), async {
        let remote = client.model("test", "waiting");
        let stream = remote.stream(&CompletionRequest::user("hi")).await.unwrap();
        model.started.notified().await;
        assert!(model.active.try_lock().is_err());
        drop(stream);
        drop(model.active.lock().await);
    })
    .await
    .unwrap();
    task.abort();
}
