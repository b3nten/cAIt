use std::{sync::Arc, time::Duration};

use cait_client::{Client, EventKind, IdleReason, ServerEvent, Session, SessionOptions};
use cait_core::{Script, ScriptedModel};
use cait_server::{Config, Server};
use tokio::time::timeout;

async fn turn(thread: &mut Session, prompt: &str) {
    thread.say(prompt).await.unwrap();
    loop {
        match thread.next().await.unwrap().kind {
            EventKind::Idle {
                reason: IdleReason::TurnComplete,
            } => return,
            EventKind::Failed { error } => panic!("{error}"),
            _ => {}
        }
    }
}

async fn next_title(thread: &mut Session) -> String {
    loop {
        if let ServerEvent::SessionUpdated(session) = thread.next_event().await.unwrap() {
            return session.title;
        }
    }
}

#[tokio::test]
async fn each_thread_generates_one_title_and_only_main_names_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let model = Arc::new(ScriptedModel::new(vec![
        Script::says("side reply"),
        Script::says("Side discussion"),
        Script::says("Added tests"),
        Script::says("\"Parser coverage\""),
        Script::says("Checked"),
        Script::says("Here is why"),
        Script::says("Understanding test cases"),
    ]));
    let provider = model.clone();
    let listener = Server::load_or_init_in(dir.path())
        .unwrap()
        .with_resolver(move |_, _| Ok(provider.clone()))
        .bind()
        .await
        .unwrap();
    let client = Client::new(listener.endpoint().clone());
    let service = tokio::spawn(listener.serve());
    timeout(Duration::from_secs(5), async {
        let session = client.create_session(1, "New").await.unwrap();
        let mut options = SessionOptions::new("mock", "main");
        options.system = Some("Private system instructions".into());
        let mut main = client
            .create_thread(session.id, options.clone())
            .await
            .unwrap();
        let mut side = client.create_thread(session.id, options).await.unwrap();
        turn(&mut side, "Side task").await;
        let next_thread_title = async |live: &mut Session| loop {
            if let ServerEvent::ThreadUpdated(thread) = live.next_event().await.unwrap() {
                break (thread.id, thread.title);
            }
        };
        assert_eq!(
            next_thread_title(&mut main).await,
            (side.id(), "Side task".into())
        );
        assert_eq!(
            next_thread_title(&mut main).await,
            (side.id(), "Side discussion".into())
        );
        assert_eq!(client.sessions(1).await.unwrap()[0].title, "New");
        turn(&mut main, "Please test the parser.").await;
        assert_eq!(next_title(&mut side).await, "test the parser");
        assert_eq!(next_title(&mut side).await, "Parser coverage");
        assert_eq!(next_title(&mut main).await, "Parser coverage");
        turn(&mut main, "Check the output").await;
        assert_eq!(
            client.sessions(1).await.unwrap()[0].title,
            "Parser coverage"
        );
        let history = client
            .attach(main.id())
            .await
            .unwrap()
            .snapshot()
            .messages();
        assert_eq!(history.len(), 4);
        assert_eq!(history[3].text(), "Checked");
        let fork = client.fork_thread(main.id()).await.unwrap();
        let mut questions = client.attach(fork.id).await.unwrap();
        assert_eq!(questions.snapshot().messages(), history);
        turn(&mut questions, "Why these tests?").await;
        assert_eq!(
            next_thread_title(&mut questions).await,
            (fork.id, "Understanding test cases".into())
        );
        let threads = client.threads(session.id).await.unwrap();
        assert_eq!(threads[0].title, "Parser coverage");
        assert_eq!(threads[1].title, "Side discussion");
        assert_eq!(threads[2].title, "Understanding test cases");
        let requests = model.requests();
        assert_eq!(requests.len(), 7);
        assert_eq!(
            requests[6].messages[0].text(),
            "User: Why these tests?\nAssistant: Here is why"
        );
        let title = &requests[3];
        assert!(title.tools.is_empty());
        assert_eq!(title.messages.len(), 1);
        assert_eq!(
            title.messages[0].text(),
            "User: Please test the parser.\nAssistant: Added tests"
        );
        assert!(!title.system.as_ref().unwrap().contains("Private"));
    })
    .await
    .unwrap();
    service.abort();
}

#[tokio::test]
async fn a_stalled_named_title_model_does_not_delay_chat_or_renaming() {
    let dir = tempfile::tempdir().unwrap();
    Config::parse(r#"(title_model: Named(provider: "other", model: "small"))"#)
        .unwrap()
        .save(&dir.path().join(Config::FILE_NAME))
        .unwrap();
    let model = Arc::new(ScriptedModel::new(vec![
        Script::says("one"),
        Script::says("two"),
        Script::says("three"),
    ]));
    let titles = Arc::new(ScriptedModel::new(vec![Script::hanging("pending")]));
    let provider = titles.clone();
    let listener = Server::load_or_init_in(dir.path())
        .unwrap()
        .with_resolver(move |provider_id, name| match (provider_id, name) {
            ("other", "small") => Ok(provider.clone()),
            ("mock", "main") => Ok(model.clone()),
            _ => panic!("unexpected provider or model"),
        })
        .bind()
        .await
        .unwrap();
    let client = Client::new(listener.endpoint().clone());
    let service = tokio::spawn(listener.serve());
    timeout(Duration::from_secs(5), async {
        let session = client.create_session(1, "New").await.unwrap();
        let mut thread = client
            .create_thread(session.id, SessionOptions::new("mock", "main"))
            .await
            .unwrap();
        turn(&mut thread, "First topic").await;
        while titles.requests().is_empty() {
            tokio::task::yield_now().await;
        }
        turn(&mut thread, "Another topic").await;
        assert_eq!(
            client.sessions(1).await.unwrap()[0].title,
            "First topic · Another topic"
        );
        let renamed = client.set_title(session.id, "Custom title").await.unwrap();
        turn(&mut thread, "Next topic").await;
        assert_eq!(client.sessions(1).await.unwrap(), [renamed]);
        assert_eq!(titles.requests().len(), 1);
    })
    .await
    .unwrap();
    service.abort();
}
