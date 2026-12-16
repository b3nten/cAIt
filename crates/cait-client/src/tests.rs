use super::*;
use std::net::Ipv4Addr;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

async fn endpoint() -> (TcpListener, Client) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let client = Client::new(Endpoint {
        port: listener.local_addr().unwrap().port(),
        token: format!("{}{}", "a".repeat(32), "b".repeat(32)),
    });
    (listener, client)
}

async fn headers(reader: &mut BufReader<TcpStream>) -> String {
    let mut request = String::new();
    while !request.ends_with("\r\n\r\n") {
        assert_ne!(reader.read_line(&mut request).await.unwrap(), 0);
    }
    request
}

fn field<'a>(request: &'a str, name: &str) -> Option<&'a str> {
    request
        .lines()
        .filter_map(|line| line.split_once(": "))
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
}

async fn verified_request(
    socket: &TcpListener,
    endpoint: &Endpoint,
) -> (BufReader<TcpStream>, String, Vec<u8>) {
    let (conn, _) = socket.accept().await.unwrap();
    let mut io = BufReader::new(conn);
    let hello = headers(&mut io).await;
    let server = "f".repeat(64);
    let proof = Handshake::new(endpoint, field(&hello, CHALLENGE).unwrap(), &server).unwrap();
    let reply = format!(
        "HTTP/1.1 204 No Content\r\n{CHALLENGE}: {server}\r\n{PROOF}: {}\r\n\r\n",
        proof.server
    );
    io.write_all(reply.as_bytes()).await.unwrap();
    let request = headers(&mut io).await;
    assert_eq!(field(&request, "authorization").unwrap(), proof.client);
    let len = field(&request, "content-length").unwrap_or("0");
    let mut body = vec![0; len.parse().unwrap()];
    io.read_exact(&mut body).await.unwrap();
    (io, request, body)
}

#[tokio::test]
async fn an_impostor_on_a_reused_port_never_receives_the_request() {
    let (socket, client) = endpoint().await;
    let peer = tokio::spawn(async move {
        for _ in 0..4 {
            let (conn, _) = socket.accept().await.unwrap();
            let mut io = BufReader::new(conn);
            let hello = headers(&mut io).await;
            assert!(hello.starts_with("GET /v3/auth HTTP/1.1\r\n"));
            assert!(!hello.contains(&"a".repeat(32)));
            assert!(!hello.contains(&"b".repeat(32)));
            assert!(!hello.contains("sensitive"));
            let nonce = field(&hello, CHALLENGE).unwrap();
            let echo = format!(
                "HTTP/1.1 204 No Content\r\n{CHALLENGE}: {nonce}\r\n{PROOF}: {nonce}\r\n\r\n"
            );
            io.write_all(echo.as_bytes()).await.unwrap();
            let mut rest = vec![];
            io.read_to_end(&mut rest).await.unwrap();
            assert!(rest.is_empty());
        }
    });
    assert!(matches!(client.list().await, Err(Error::Protocol)));
    assert!(matches!(
        client
            .add_provider(ProviderRegistration {
                id: "provider".into(),
                api_key: Some("sensitive".into()),
                oauth: None,
            })
            .await,
        Err(Error::Protocol)
    ));
    assert!(
        client
            .model("provider", "model")
            .complete(&CompletionRequest::user("sensitive"))
            .await
            .is_err()
    );
    assert!(matches!(
        client
            .create(SessionOptions::new("provider", "sensitive"))
            .await,
        Err(Error::Protocol)
    ));
    peer.await.unwrap();
}

#[tokio::test]
async fn a_verified_connection_cannot_redirect_a_provider_registration() {
    let (socket, client) = endpoint().await;
    let endpoint = client.0.clone();
    let other = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let target = other.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (mut io, request, _) = verified_request(&socket, &endpoint).await;
        assert!(request.starts_with("POST /v3/providers HTTP/1.1\r\n"));
        let redirect = format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{target}/\r\nContent-Length: 0\r\n\r\n"
        );
        io.write_all(redirect.as_bytes()).await.unwrap();
    });
    let registration = ProviderRegistration {
        id: "test".into(),
        api_key: Some("sensitive".into()),
        oauth: None,
    };
    tokio::select! {
        result = client.add_provider(registration) => assert!(matches!(result, Err(Error::Server(_)))),
        _ = other.accept() => panic!("redirect followed"),
    }
    peer.await.unwrap();
}

#[tokio::test]
async fn thread_actions_return_metadata_without_attaching() {
    let (socket, client) = endpoint().await;
    let endpoint = client.0.clone();
    let peer = tokio::spawn(async move {
        let mut thread = serde_json::json!({
            "id": 42, "session_id": 7, "title": "Branch", "parent_thread_id": 31,
            "fork_point": 4, "options": SessionOptions::new("mock", "test")
        });
        let fork = thread.to_string();
        thread["title"] = "Revised".into();
        let session = serde_json::json!({
            "id": 7, "workspace_id": 1, "title": "Revised", "main_thread_id": 42, "auto_approve": false
        }).to_string();
        for (action, expected_body, response) in [
            ("POST /v3/threads/31/fork", "", fork),
            (
                "PUT /v3/threads/42/title",
                r#"{"title":"Revised"}"#,
                thread.to_string(),
            ),
            ("POST /v3/threads/42/promote", "", session.clone()),
            ("DELETE /v3/threads/31", "", session),
        ] {
            let (mut io, request, body) = verified_request(&socket, &endpoint).await;
            assert!(request.starts_with(&format!("{action} HTTP/1.1\r\n")));
            assert_eq!(body, expected_body.as_bytes());
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{response}",
                response.len()
            );
            io.write_all(reply.as_bytes()).await.unwrap();
        }
    });
    let parent = ThreadId(31);
    let fork = client.fork_thread(parent).await.unwrap();
    assert_eq!(fork.parent_thread_id, Some(parent));
    assert_eq!(fork.fork_point, 4);
    let renamed = client.set_thread_title(fork.id, "Revised").await.unwrap();
    assert_eq!(renamed.title, "Revised");
    let session = client.promote_thread(renamed.id).await.unwrap();
    assert_eq!(session.main_thread_id, Some(fork.id));
    assert_eq!(client.delete_thread(parent).await.unwrap(), session);
    peer.await.unwrap();
}

#[tokio::test]
async fn premature_eof_is_not_a_successful_partial_answer() {
    let (socket, client) = endpoint().await;
    let endpoint = client.0.clone();
    let peer = tokio::spawn(async move {
        let (mut io, request, _) = verified_request(&socket, &endpoint).await;
        assert!(request.starts_with("POST /v3/completions HTTP/1.1\r\n"));
        let draft = CompletionEvent::Delta(cait_core::Delta::text("draft"));
        let data = format!("data: {}\r\n\r\n", serde_json::to_string(&draft).unwrap());
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{data}",
            data.len()
        );
        io.write_all(reply.as_bytes()).await.unwrap();
    });
    let mut stream = client
        .model("provider", "model")
        .stream(&CompletionRequest::user("hi"))
        .await
        .unwrap();
    assert_eq!(
        stream.next().await.unwrap().unwrap(),
        cait_core::Delta::text("draft")
    );
    assert!(stream.finish().await.is_err());
    peer.await.unwrap();
}
