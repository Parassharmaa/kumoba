use super::*;
use futures_util::{SinkExt, StreamExt};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tokio_tungstenite::{accept_async, tungstenite::Message};

async fn mock(action: Action, request: &str, body: &str) -> ApiResult<Value> {
    let (client, mut server) = tokio::io::duplex(4096);
    let serve = async {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(server.read_u8().await.unwrap());
        }
        assert!(String::from_utf8(head).unwrap().starts_with(request));
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let _ = server.write_all(response.as_bytes()).await;
        drop(server);
    };
    let client = std::cell::RefCell::new(Some(client));
    let ((), result) = tokio::join!(
        serve,
        run(action, || std::future::ready(Ok(client
            .borrow_mut()
            .take()
            .unwrap())))
    );
    result
}

#[tokio::test]
async fn tab_operations_and_limits() {
    let page = r#"{"type":"page","id":"abc","title":"Test","url":"about:blank"}"#;
    let tabs = mock(
        Action::Tabs,
        "GET /json/list ",
        &format!(r#"[{{"type":"worker","id":"x","title":"","url":""}},{page}]"#),
    )
    .await
    .unwrap();
    assert_eq!(
        tabs,
        json!({"tabs":[{"id":"abc","title":"Test","url":"about:blank","active":true}]})
    );
    assert_eq!(
        mock(
            Action::Open("https://example.org/?x=a&y=b".into()),
            "PUT /json/new?https%3A%2F%2Fexample.org%2F%3Fx%3Da%26y%3Db ",
            page
        )
        .await
        .unwrap()["id"],
        "abc"
    );
    mock(
        Action::Activate("abc".into()),
        "GET /json/activate/abc ",
        "Target activated",
    )
    .await
    .unwrap();
    mock(
        Action::Close("abc".into()),
        "GET /json/close/abc ",
        "Target closing",
    )
    .await
    .unwrap();
    assert_eq!(
        mock(Action::Tabs, "GET", "[]").await.unwrap_err().status(),
        409
    );
    assert_eq!(
        mock(Action::Tabs, "GET", &" ".repeat(1024 * 1024 + 1))
            .await
            .unwrap_err()
            .status(),
        502
    );
}

#[test]
fn rejects_invalid_targets() {
    for url in [
        "file:///etc/passwd",
        "javascript:alert(1)",
        "data:text/html,test",
        "chrome://settings",
        "https://a\r\nx",
    ] {
        assert!(address(url).is_err());
    }
    assert!(tab_id("../bad").is_err());
    assert!(target(Some(0), None).is_err());
    assert!(target(Some(1), Some("button".into())).is_err());
    assert!(target(None, None).is_err());
}

async fn rpc(action: Action, replies: Vec<(&str, Value)>) -> ApiResult<Value> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let serve = async {
        let mut ws = accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        for (expected, reply) in replies {
            let msg = loop {
                let msg = ws.next().await.unwrap().unwrap();
                if msg.is_text() {
                    break msg;
                }
            };
            let request: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
            assert!(msg.to_text().unwrap().contains(expected));
            ws.send(Message::Ping("ping".into())).await.unwrap();
            ws.send(Message::text(r#"{"id":999,"result":{}}"#))
                .await
                .unwrap();
            let mut response = reply;
            response["id"] = request["id"].clone();

            if request["method"] == "Page.navigate" {
                for loader in ["old", "new"] {
                    ws.send(Message::text(json!({"method":"Page.lifecycleEvent","params":{"name":"load","frameId":"main","loaderId":loader}}).to_string())).await.unwrap();
                }
            }
            ws.send(Message::text(response.to_string())).await.unwrap();
        }
    };
    let ((), result) = tokio::join!(
        serve,
        run(action, || async { Ok(TcpStream::connect(addr).await?) })
    );
    result
}

#[tokio::test]
async fn navigation_and_dom_commands() {
    let id = Some("a".into());
    rpc(
        Action::Navigate(Navigate {
            url: "https://example.org".into(),
            tab_id: id.clone(),
        }),
        vec![
            ("Page.enable", json!({"result":{}})),
            ("Page.setLifecycleEventsEnabled", json!({"result":{}})),
            (
                "Page.navigate",
                json!({"result":{"frameId":"main","loaderId":"new"}}),
            ),
        ],
    )
    .await
    .unwrap();
    let evaluated = |value: Value| json!({"result":{"result":{"value":value}}});
    let snapshot = rpc(
        Action::Snapshot(id.clone()),
        vec![(
            "Runtime.evaluate",
            evaluated(json!({"elements":[{"index":1}],"truncated":false})),
        )],
    )
    .await
    .unwrap();
    assert_eq!(snapshot["elements"][0]["index"], 1);
    let click = || {
        Action::Click(Click {
            index: Some(1),
            selector: None,
            tab_id: id.clone(),
        })
    };
    rpc(
        click(),
        vec![(r#"\"index\":1"#, evaluated(json!({"ok":true})))],
    )
    .await
    .unwrap();
    rpc(
        Action::Type(Type {
            index: Some(1),
            selector: None,
            tab_id: id.clone(),
            text: "hello".into(),
            clear: true,
            submit: false,
        }),
        vec![("hello", evaluated(json!({"ok":true})))],
    )
    .await
    .unwrap();
    for error in [
        evaluated(json!({"error":"stale index"})),
        json!({"error":{"message":"missing tab"}}),
        json!({"result":{"exceptionDetails":{}}}),
    ] {
        assert_eq!(
            rpc(click(), vec![("Runtime.evaluate", error)])
                .await
                .unwrap_err()
                .status(),
            409
        );
    }
}

#[tokio::test(start_paused = true)]
async fn hung_discovery_is_cancelled() {
    let (client, _silent) = tokio::io::duplex(4096);
    let client = std::cell::RefCell::new(Some(client));
    let error = bounded(Action::Tabs, || {
        std::future::ready(Ok(client.borrow_mut().take().unwrap()))
    })
    .await
    .unwrap_err();
    assert_eq!(error.status(), 504);
}

#[tokio::test]
async fn oversized_or_closed_websocket_fails() {
    for message in [
        Message::Close(None),
        Message::text("x".repeat(1024 * 1024 + 1)),
    ] {
        let (client, server) = tokio::io::duplex(8192);
        let serve = async {
            let mut ws = accept_async(server).await.unwrap();
            assert!(ws.next().await.unwrap().unwrap().is_text());
            let _ = ws.send(message).await;
        };
        let inspect = async {
            let mut page = cdp::Page::connect(client, "a").await.unwrap();
            page.evaluate(json!({"snapshot":true})).await
        };
        let ((), result) = tokio::join!(serve, inspect);
        assert_eq!(result.unwrap_err().status(), 502);
    }
}
