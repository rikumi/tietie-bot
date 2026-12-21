//! Reply context and platform extra fields must reach every client.

use std::sync::Arc;

use anyhow::Result;
use axum::http::StatusCode;
use serde_json::{json, Value};
use tempfile::tempdir;
use tokio::sync::Mutex;

use tietie_bot::clients::discord::DiscordUserBotClient;
use tietie_bot::clients::discord_bot::DiscordBotClient;
use tietie_bot::clients::{GenericClient, MessageToSend};
use tietie_bot::db::Database;

fn discord_message(referenced: Value) -> Value {
    json!({
        "id": "m-2",
        "channel_id": "ch-1",
        "content": "hello",
        "author": { "id": "u-1", "username": "alice" },
        "referenced_message": referenced
    })
}

#[test]
fn discord_user_bot_carries_the_replied_message() {
    let dc = DiscordUserBotClient::with_api_base(
        "tok".to_string(),
        "user".to_string(),
        "http://127.0.0.1:1".to_string(),
    );
    let msg = dc.transform_message(&discord_message(json!({
        "id": "m-1",
        "content": "the original",
        "author": { "id": "u-2", "username": "bob" }
    })));
    assert_eq!(msg.message_id_replied.as_deref(), Some("m-1"));
    let replied = msg.message_replied.expect("replied message present");
    assert_eq!(replied.text, "the original");
    assert_eq!(replied.user_id, "u-2");
}

#[test]
fn discord_bot_carries_the_replied_message() {
    let dir = tempdir().expect("tempdir");
    let db = Database::open(dir.path().join("reply.db")).expect("db");
    let dcb = DiscordBotClient::new("tok".into(), "cid".into(), "贴贴 Bot".into(), db);
    let msg = dcb.transform_message(&discord_message(json!({
        "id": "m-1",
        "content": "the original",
        "author": { "id": "u-2", "username": "bob" }
    })));
    let replied = msg.message_replied.expect("replied message present");
    assert_eq!(replied.text, "the original");
    assert_eq!(replied.user_id, "u-2");
}

#[tokio::test]
async fn discord_send_merges_the_platform_extra_fields() -> Result<()> {
    let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let b = Arc::clone(&bodies);
    let mock = axum::Router::new().route(
        "/channels/{id}/messages",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
            let b = Arc::clone(&b);
            async move {
                b.lock().await.push(body);
                axum::Json(json!({ "id": "m-9", "content": "x" }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, mock).await;
    });
    let dc = DiscordUserBotClient::with_api_base(
        "tok".to_string(),
        "user".to_string(),
        format!("http://127.0.0.1:{port}"),
    );
    dc.send_message(MessageToSend {
        client_name: "discord".to_string(),
        chat_id: "ch-1".to_string(),
        text: "hello".to_string(),
        platform_message_extra: Some(json!({ "embeds": [{ "title": "t" }] })),
        ..Default::default()
    })
    .await?;
    assert_eq!(
        bodies.lock().await[0]["embeds"][0]["title"],
        "t",
        "caller-supplied extra fields reach the Discord request body"
    );
    srv.abort();
    Ok(())
}

#[tokio::test]
async fn discord_bot_edit_merges_the_platform_extra_fields() -> Result<()> {
    let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let b = Arc::clone(&bodies);
    let mock = axum::Router::new().route(
        "/channels/{id}/messages/{mid}",
        axum::routing::patch(move |axum::Json(body): axum::Json<Value>| {
            let b = Arc::clone(&b);
            async move {
                b.lock().await.push(body);
                (StatusCode::OK, axum::Json(json!({ "id": "m-9" })))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, mock).await;
    });
    let dir = tempdir()?;
    let db = Database::open(dir.path().join("edit.db"))?;
    let dcb = DiscordBotClient::with_api_base(
        "tok".into(),
        "app-1".into(),
        "贴贴 Bot".into(),
        format!("http://127.0.0.1:{port}"),
        db,
    );
    dcb.edit_message(tietie_bot::clients::MessageToEdit {
        client_name: "discord-bot".to_string(),
        chat_id: "ch-1".to_string(),
        message_id: "m-1".to_string(),
        text: "edited".to_string(),
        platform_message_extra: Some(json!({ "embeds": [{ "title": "e" }] })),
        ..Default::default()
    })
    .await?;
    assert_eq!(
        bodies.lock().await[0]["embeds"][0]["title"],
        "e",
        "caller-supplied extra fields reach the Discord edit body"
    );
    srv.abort();
    Ok(())
}

#[test]
fn bridged_command_detection_matches_the_typescript_shape() {
    use tietie_bot::clients::is_bridged_command;
    assert!(is_bridged_command("/echo hi"));
    assert!(is_bridged_command("/s"));
    assert!(is_bridged_command("/_hidden"));
    assert!(is_bridged_command("/tietie 1"));
    // A slash followed by a non-ASCII character is a plain message, not a
    // bot command (the TypeScript client's \w is ASCII only).
    assert!(!is_bridged_command("/中文"));
    assert!(!is_bridged_command("hello"));
    assert!(!is_bridged_command("/"));
    assert!(!is_bridged_command(" /echo"));
}

#[tokio::test]
async fn matrix_reply_carries_the_replied_user() -> Result<()> {
    use tietie_bot::clients::matrix::MatrixUserBotClient;

    let mock = axum::Router::new()
        .route(
            "/_matrix/client/v3/profile/{user}",
            axum::routing::get(
                |axum::extract::Path(user): axum::extract::Path<String>| async move {
                    axum::Json(json!({ "displayname": format!("{user}-name") }))
                },
            ),
        )
        .route(
            "/_matrix/client/v3/rooms/{room}/event/{event}",
            axum::routing::get(
                |axum::extract::Path((_room, event)): axum::extract::Path<(String, String)>| async move {
                    if event == "$orig" {
                        (
                            StatusCode::OK,
                            axum::Json(json!({
                                "event_id": "$orig",
                                "sender": "@bob:example.org",
                                "type": "m.room.message",
                                "origin_server_ts": 1700000000000i64,
                                "content": { "msgtype": "m.text", "body": "the original" }
                            })),
                        )
                    } else {
                        (
                            StatusCode::NOT_FOUND,
                            axum::Json(json!({ "errcode": "M_NOT_FOUND" })),
                        )
                    }
                },
            ),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, mock).await;
    });
    let dir = tempdir()?;
    let mx = MatrixUserBotClient::new(
        format!("http://127.0.0.1:{port}"),
        "mx-token".to_string(),
        "https://bot.test".to_string(),
        dir.path().join("mx.json"),
    );
    let reply = json!({
        "event_id": "$reply",
        "sender": "@alice:example.org",
        "type": "m.room.message",
        "origin_server_ts": 1700000001000i64,
        "content": {
            "msgtype": "m.text",
            "body": "answer",
            "m.relates_to": { "m.in_reply_to": { "event_id": "$orig" } }
        }
    });
    let msg = mx
        .transform_event("!room:example.org", &reply)
        .await
        .expect("reply message");
    assert_eq!(msg.message_id_replied.as_deref(), Some("$orig"));
    let replied = msg.message_replied.expect("replied message");
    assert_eq!(replied.text, "the original");
    assert_eq!(
        msg.user_id_replied.as_deref(),
        Some("@bob:example.org"),
        "/tag reads user_id_replied"
    );
    assert_eq!(
        msg.user_name_replied.as_deref(),
        Some("@bob:example.org-name"),
        "/tietie reads user_name_replied"
    );
    srv.abort();
    Ok(())
}

#[test]
fn interaction_create_only_accepts_chat_input_commands() {
    use tietie_bot::clients::discord_bot::is_chat_input_interaction;
    // discord.js isChatInputCommand(): type 2 (APPLICATION_COMMAND) with
    // data.type 1 (CHAT_INPUT).
    assert!(is_chat_input_interaction(&json!({ "type": 2, "data": { "type": 1 } })));
    // A context-menu command carries data.type 2 or 3.
    assert!(!is_chat_input_interaction(&json!({ "type": 2, "data": { "type": 2 } })));
    assert!(!is_chat_input_interaction(&json!({ "type": 2, "data": { "type": 3 } })));
    // Message components (type 3) and other interaction types are not commands.
    assert!(!is_chat_input_interaction(&json!({ "type": 3, "data": { "type": 1 } })));
    assert!(!is_chat_input_interaction(&json!({ "type": 5 })));
    // A payload without data.type is not a chat input command.
    assert!(!is_chat_input_interaction(&json!({ "type": 2, "data": {} })));
}
