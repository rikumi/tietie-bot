use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine as _;
use p256::SecretKey;
use serde_json::{json, Value};
use tempfile::tempdir;
use tokio::sync::{mpsc, Mutex};
use tower_compat::call_router;

use tietie_bot::clients::discord::{
    convert_discord_message, extract_discord_media, DiscordUserApiError, DiscordUserBotClient,
};
use tietie_bot::clients::discord_bot::{DiscordBotApiError, DiscordBotClient};
use tietie_bot::clients::matrix::{MatrixApiError, MatrixUserBotClient};
use tietie_bot::clients::telegram::{
    to_telegram_reaction_emoji, TelegramApiError, TelegramBotClient,
};
use tietie_bot::clients::twitter::crypto::{
    build_franking_data, decode_edit_contents, decode_plaintext_message_contents,
    derive_attachment_key, derive_message_key,
    decode_reaction_contents, decode_thrift_struct, decode_xchat_encoded_event,
    decrypt_secret_stream, decrypt_with_secretbox,
    encode_edit_contents, encode_message_create_event, encode_plaintext_message_contents,
    encode_reaction_contents, encrypt_secret_stream, encrypt_with_secretbox, extract_url_entities,
    import_p256_secret_key, is_private_ip, is_private_or_local_host, probe_image_size,
    sign_and_encode_message_event_signature, store_xchat_media, unwrap_conversation_key,
    ThriftValue, ThriftWriter, XChatEditContents, XChatReactionContents, XChatReplyTarget,
};
use tietie_bot::clients::twitter::TwitterGroupClient;
use tietie_bot::clients::{
    apply_bridging_prefix, prepend_bridging_prefix, render_entities, ClientEvent, ClientSet,
    GenericClient, GenericMedia, GenericMessage, GenericMessageEntity, GenericMessageReaction,
    MediaType, MessageToEdit, MessageToSend, ReactionStack,
};
use tietie_bot::commands::js_runtime::{resolve_commands_dir, JsCommandRuntime};
use tietie_bot::commands::{
    all_command_specs, bridge as bridge_cmd, command_specs, handle_incoming_message, CommandContext,
};
use tietie_bot::config::{AppConfig, TwitterConfig, TwitterConversationKey};
use tietie_bot::db::bridge::format_bridge_migration_report;
use tietie_bot::db::Database;
use tietie_bot::log_sink::{LogLevel, LogSink, LogSinkOptions};
use tietie_bot::server::{build_router, sanitize_server_path, ServerState};
use tietie_bot::utils::update::{
    branch_slug, has_git_repo, parse_github_repo_slug, resolve_update_branch, run_update_pipeline,
    UpdateOptions, UpdateOutcome, UpdateTarget,
};

mod tower_compat {
    use axum::body::Body;
    use axum::http::Request;
    use axum::response::Response;
    use axum::Router;

    pub async fn call_router(router: Router, req: Request<Body>) -> Response {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let uri = format!("http://{addr}{}", req.uri());
        let method = req.method().clone();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let resp = client.request(method, uri).send().await.unwrap();
        let status = resp.status();
        let mut builder = axum::http::Response::builder().status(status);
        for (k, v) in resp.headers() {
            builder = builder.header(k, v);
        }
        let bytes = resp.bytes().await.unwrap();
        server.abort();
        builder.body(Body::from(bytes)).unwrap()
    }
}

struct MockClient {
    name: &'static str,
    sent: Mutex<Vec<MessageToSend>>,
    edited: Mutex<Vec<MessageToEdit>>,
    reactions: Mutex<Vec<GenericMessageReaction>>,
    fail_kicked: bool,
    confirm_removed: bool,
}

impl MockClient {
    fn new(name: &'static str) -> Arc<Self> {
        Arc::new(Self {
            name,
            sent: Mutex::new(Vec::new()),
            edited: Mutex::new(Vec::new()),
            reactions: Mutex::new(Vec::new()),
            fail_kicked: false,
            confirm_removed: false,
        })
    }

    fn kicked(name: &'static str, confirm_removed: bool) -> Arc<Self> {
        Arc::new(Self {
            name,
            sent: Mutex::new(Vec::new()),
            edited: Mutex::new(Vec::new()),
            reactions: Mutex::new(Vec::new()),
            fail_kicked: true,
            confirm_removed,
        })
    }
}

#[async_trait]
impl GenericClient for MockClient {
    fn name(&self) -> &'static str {
        self.name
    }
    async fn start(&self, _tx: mpsc::UnboundedSender<ClientEvent>) -> Result<()> {
        Ok(())
    }
    async fn send_message(&self, message: MessageToSend) -> Result<GenericMessage> {
        if self.fail_kicked {
            return Err(anyhow!("bot was kicked"));
        }
        let mut guard = self.sent.lock().await;
        let idx = guard.len() + 1;
        let chat_id = message.chat_id.clone();
        let text = message.text.clone();
        guard.push(message);
        Ok(GenericMessage {
            client_name: self.name.to_string(),
            chat_id,
            message_id: format!("{}-msg-{idx}", self.name),
            user_id: "bot".to_string(),
            text,
            ..Default::default()
        })
    }
    async fn edit_message(&self, message: MessageToEdit) -> Result<()> {
        self.edited.lock().await.push(message);
        Ok(())
    }
    async fn apply_reaction(&self, reaction: GenericMessageReaction) -> Result<()> {
        self.reactions.lock().await.push(reaction);
        Ok(())
    }
    async fn get_chat_title(&self, chat_id: &str) -> Result<Option<String>> {
        Ok(Some(format!("{}-title-{chat_id}", self.name)))
    }
    fn is_possibly_kicked_error(&self, _error: &anyhow::Error) -> bool {
        self.fail_kicked
    }
    async fn verify_removed_from_chat(&self, _chat_id: &str, _error: &anyhow::Error) -> bool {
        self.confirm_removed
    }
}

#[tokio::test]
async fn bridge_v2_migration_locked_merge_and_report() -> Result<()> {
    let dir = tempdir()?;
    let db_path = dir.path().join("test.db");

    // Seed legacy `bridge` table before Database::init_all
    {
        let conn = rusqlite::Connection::open(&db_path)?;
        conn.execute(
            "CREATE TABLE bridge (from_client TEXT NOT NULL, from_chat_id TEXT NOT NULL, to_client TEXT NOT NULL, to_chat_id TEXT NOT NULL)",
            [],
        )?;
        conn.execute("INSERT INTO bridge VALUES ('migA', '1', 'migB', '2')", [])?;
        conn.execute("INSERT INTO bridge VALUES ('migB', '2', 'migC', '3')", [])?;
        conn.execute("INSERT INTO bridge VALUES ('migC', '3', 'migB', '2')", [])?;
        conn.execute("INSERT INTO bridge VALUES ('migD', '4', 'migE', '5')", [])?;
        conn.execute("INSERT INTO bridge VALUES ('migSelf', '9', 'migSelf', '9')", [])?;
    }

    let db = Database::open(&db_path)?;
    db.init_all().await?;

    let report = db
        .consume_bridge_migration_report()
        .await
        .expect("should emit migration report once");
    assert_eq!(report.legacy_row_count, 5);
    assert_eq!(report.groups.len(), 2);
    assert!(db.consume_bridge_migration_report().await.is_none());

    let chunks = format_bridge_migration_report(
        &report,
        |c, id| async move {
            if c == "migA" && id == "1" {
                Some("测试主群".to_string())
            } else {
                None
            }
        },
        1400,
    )
    .await;
    let joined = chunks.join("\n");
    assert!(joined.contains("migA: 1「测试主群」"));
    assert!(joined.contains("migC: 3"));

    // Connected components verified
    let g_a = db.get_bridge_group("migA", "1").await?.unwrap();
    let g_c = db.get_bridge_group("migC", "3").await?.unwrap();
    let g_d = db.get_bridge_group("migD", "4").await?.unwrap();
    assert_eq!(g_a.group_id, g_c.group_id);
    assert_ne!(g_a.group_id, g_d.group_id);
    assert_eq!(g_a.members.len(), 3);
    assert!(db.get_bridge_group("migSelf", "9").await?.is_none());

    // Concurrent locked merge across three groups
    db.register_bridge("g1", "a", "g1", "b").await?;
    db.register_bridge("g2", "a", "g2", "b").await?;
    db.register_bridge("g3", "a", "g3", "b").await?;
    let (m1, m2) = tokio::join!(
        db.register_bridge("g1", "b", "g2", "a"),
        db.register_bridge("g2", "b", "g3", "a"),
    );
    assert!(m1?.unwrap().merged);
    assert!(m2?.unwrap().merged);
    let merged = db.get_bridge_group("g1", "a").await?.unwrap();
    assert_eq!(merged.members.len(), 6);

    // Removing from 2-member group dissolves orphan
    let rm = db.remove_bridge("migD", "4").await?;
    assert!(rm.removed && rm.dissolved);
    assert!(db.get_bridge_group("migE", "5").await?.is_none());
    Ok(())
}

#[tokio::test]
async fn client_set_transitive_group_and_kicked_chat_handling() -> Result<()> {
    let dir = tempdir()?;
    let db = Database::open(dir.path().join("bridge.db"))?;
    db.init_all().await?;

    db.register_bridge("mockA", "1", "mockB", "2").await?;
    db.register_bridge("mockB", "2", "mockC", "3").await?;

    let clients = ClientSet::new(db.clone(), None);
    let a = MockClient::new("mockA");
    let b = MockClient::new("mockB");
    let c = MockClient::new("mockC");
    clients.register_client(a.clone()).await;
    clients.register_client(b.clone()).await;
    clients.register_client(c.clone()).await;

    let bridged = clients
        .bridge_message(GenericMessage {
            client_name: "mockA".to_string(),
            chat_id: "1".to_string(),
            message_id: "a-1".to_string(),
            user_id: "u1".to_string(),
            user_display_name: Some("Alice".to_string()),
            text: "ping".to_string(),
            ..Default::default()
        })
        .await;
    assert_eq!(bridged.len(), 2);

    let b_id = clients
        .convert_recent_message_id("mockA", "1", "a-1", "mockB", "2")
        .await
        .unwrap()
        .0;
    let c_id = clients
        .convert_recent_message_id("mockB", "2", &b_id, "mockC", "3")
        .await
        .unwrap()
        .0;

    clients
        .bridge_reaction(GenericMessageReaction {
            client_name: "mockB".to_string(),
            chat_id: "2".to_string(),
            message_id: b_id,
            user_id: Some("u2".to_string()),
            reaction: "🔥".to_string(),
            ..Default::default()
        })
        .await;
    assert_eq!(a.reactions.lock().await.len(), 1);
    assert_eq!(c.reactions.lock().await.len(), 1);
    let all_r = clients
        .get_all_reactions_for_message(&GenericMessage {
            client_name: "mockC".to_string(),
            chat_id: "3".to_string(),
            message_id: c_id,
            ..Default::default()
        })
        .await;
    assert_eq!(all_r.len(), 1);

    // Kicked client verified as removed -> peers notified & chat removed
    db.register_bridge("mockA", "10", "mockB", "20").await?;
    db.register_bridge("mockB", "20", "kickC", "30").await?;
    let kick_c = MockClient::kicked("kickC", true);
    clients.register_client(kick_c).await;

    clients
        .bridge_message(GenericMessage {
            client_name: "mockA".to_string(),
            chat_id: "10".to_string(),
            message_id: "k-1".to_string(),
            user_id: "u1".to_string(),
            text: "hello".to_string(),
            ..Default::default()
        })
        .await;
    assert!(db.get_bridge_group("kickC", "30").await?.is_none());
    assert!(a
        .sent
        .lock()
        .await
        .iter()
        .any(|m| m.text.contains("kickC: 30") && m.text.contains("移出当前桥接组")));

    // False positive: verify_removed_from_chat == false keeps bridge
    db.register_bridge("mockA", "11", "keepD", "40").await?;
    clients
        .register_client(MockClient::kicked("keepD", false))
        .await;
    clients
        .bridge_message(GenericMessage {
            client_name: "mockA".to_string(),
            chat_id: "11".to_string(),
            message_id: "k-2".to_string(),
            user_id: "u1".to_string(),
            text: "hello".to_string(),
            ..Default::default()
        })
        .await;
    assert!(db.get_bridge_group("keepD", "40").await?.is_some());

    // /bridge list command output reflects bridge_v2 group with titles
    let ctx = CommandContext {
        config: Arc::new(AppConfig::default()),
        db: db.clone(),
        clients: clients.clone(),
        telegram: None,
        http: reqwest::Client::new(),
        js_commands: None,
    };
    let mut list_msg = GenericMessage {
        client_name: "mockA".to_string(),
        chat_id: "1".to_string(),
        text: "/bridge list".to_string(),
        ..Default::default()
    };
    let list_reply = bridge_cmd::handle_slash_command(&ctx, &mut list_msg)
        .await
        .unwrap();
    assert!(list_reply.contains("当前桥接组共有 3 个会话"));
    assert!(list_reply.contains("mockB-title-2"));
    Ok(())
}

#[tokio::test]
async fn stores_commands_entities_log_sink_and_http_routes() -> Result<()> {
    let dir = tempdir()?;
    let db = Database::open(dir.path().join("stores.db"))?;
    db.init_all().await?;

    // Core database stores roundtrip
    db.set_discord_webhook_enabled("c1", false).await?;
    assert!(!db.is_discord_webhook_enabled("c1").await?);
    db.set_update_receiver_enabled("matrix", "!r:m", true).await?;
    assert!(db.is_update_receiver_enabled("matrix", "!r:m").await?);
    db.set_telegram_file_id("uniq-1", "file-v2").await?;
    assert_eq!(
        db.get_telegram_file_id("uniq-1").await?,
        Some("file-v2".to_string())
    );
    let short = db.create_short_url("https://example.com", "https://rkm.mx").await?;
    let short_id = short.rsplit('/').next().unwrap().to_string();

    // UTF-16 prefix shifting, entity rendering, ReactionStack
    let mut text = "hello".to_string();
    let mut entities = Some(vec![GenericMessageEntity {
        entity_type: "bold".to_string(),
        offset: 0,
        length: 5,
        url: None,
        code_language: None,
    }]);
    let mut prefix = None;
    prepend_bridging_prefix(&mut prefix, "🚀 ");
    apply_bridging_prefix(&mut text, &mut entities, &mut prefix);
    assert_eq!(text, "🚀 hello");
    assert_eq!(entities.unwrap()[0].offset, 3);

    let html = render_entities(
        &[GenericMessageEntity {
            entity_type: "bold".to_string(),
            offset: 0,
            length: 2,
            url: None,
            code_language: None,
        }],
        "hi\nworld",
        |s| s.replace('&', "&amp;"),
        |e, open| {
            if e.entity_type == "newline" {
                "<br>".to_string()
            } else if open {
                "<strong>".to_string()
            } else {
                "</strong>".to_string()
            }
        },
        true,
    );
    assert_eq!(html, "<strong>hi</strong>\n<br>world");

    let mut stack = ReactionStack::default();
    stack.push("k", "👍", Duration::from_secs(60));
    stack.push("k", "🔥", Duration::from_secs(60));
    assert_eq!(stack.remove("k", "🔥").as_deref(), Some("👍"));
    assert_eq!(stack.remove("k", "👍"), None);

    // Only built-in /bridge and /puppet remain in Rust compile-time command registry
    let specs = command_specs();
    let names: Vec<&str> = specs.iter().map(|s| s.command.as_str()).collect();
    assert_eq!(names, vec!["bridge", "puppet"]);
    assert_eq!(to_telegram_reaction_emoji("❤️"), "❤");
    assert_eq!(sanitize_server_path("/f/AgACAgIAAxkBA123456.jpg"), "/f/AgA…56.jpg");
    assert_eq!(
        sanitize_server_path("/xmedia/0123456789abcdef0123456789abcdef.png"),
        "/xmedia/012…ef.png"
    );

    // LogSink secret redaction over real local HTTP server
    let received = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let recv_clone = Arc::clone(&received);
    let mock_tg_app = axum::Router::new().route(
        "/bot999999:ABCDEFGHIJKLMNOPQRSTUVWXYZ123456/sendMessage",
        axum::routing::post(move |axum::Json(payload): axum::Json<serde_json::Value>| {
            let r = Arc::clone(&recv_clone);
            async move {
                r.lock().await.push(payload);
                axum::Json(json!({ "ok": true, "result": { "message_id": 1 } }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let tg_srv = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_tg_app).await;
    });

    let sink = LogSink::new(LogSinkOptions {
        token: "999999:ABCDEFGHIJKLMNOPQRSTUVWXYZ123456".to_string(),
        chat_id: "42".to_string(),
        forward_all: false,
        secrets: vec!["my-secret-value".to_string()],
        flush_interval: Duration::from_secs(60),
        api_root: format!("http://127.0.0.1:{port}"),
    });
    sink.log(
        LogLevel::Warn,
        "boom my-secret-value and 123456:ABCDEFGHIJKLMNOPQRSTUVWXYZ123456",
    )
    .await;
    sink.flush().await;
    let logs = received.lock().await;
    assert_eq!(logs.len(), 1);
    let logged_text = logs[0]["text"].as_str().unwrap();
    assert!(!logged_text.contains("my-secret-value"));
    assert!(!logged_text.contains("ABCDEFGHIJKLMNOPQRSTUVWXYZ123456"));
    tg_srv.abort();

    // TelegramBotClient kicked detection + media fallback
    let tg = TelegramBotClient::with_api_root(
        "tok".to_string(),
        "http://127.0.0.1:1".to_string(),
        "https://example.com".to_string(),
        db.clone(),
    );
    let kicked_err: anyhow::Error = TelegramApiError {
        error_code: 403,
        description: "Forbidden: bot was kicked from the group chat".to_string(),
        retry_after: None,
    }
    .into();
    assert!(tg.is_possibly_kicked_error(&kicked_err));
    let _media = GenericMedia {
        media_type: MediaType::Photo,
        url: "https://example.com/a.jpg".to_string(),
        thumbnail: None,
        mime_type: "image/jpeg".to_string(),
        filename: None,
        size: 100,
        width: None,
        height: None,
        telegram_file_id: None,
        is_animation: None,
        raw_data: None,
    };

    // HTTP routes: shorturl 302/404 and xmedia 200/404 with nosniff
    let cache_dir = dir.path().join("xmedia");
    std::fs::create_dir_all(&cache_dir)?;
    let token = "0123456789abcdef0123456789abcdef";
    let png = [0x89u8, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0];
    std::fs::write(cache_dir.join(token), png)?;

    let router = build_router(ServerState {
        config: Arc::new(AppConfig::default()),
        db,
        telegram: None,
        matrix: None,
        matrix_federation: None,
        clients: None,
        log_sink: None,
        xchat_cache_dir: cache_dir,
        http: reqwest::Client::new(),
        update_options: None,
    });

    let r_404 = call_router(
        router.clone(),
        Request::builder().uri("/s/nonexistent").body(Body::empty())?,
    )
    .await;
    assert_eq!(r_404.status(), StatusCode::NOT_FOUND);

    let r_302 = call_router(
        router.clone(),
        Request::builder()
            .uri(format!("/s/{short_id}"))
            .body(Body::empty())?,
    )
    .await;
    assert_eq!(r_302.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(r_302.headers().get("location").unwrap(), "https://rkm.mx");

    let r_media = call_router(
        router,
        Request::builder()
            .uri(format!("/xmedia/{token}.png"))
            .body(Body::empty())?,
    )
    .await;
    assert_eq!(r_media.status(), StatusCode::OK);
    assert_eq!(r_media.headers().get("content-type").unwrap(), "image/png");
    assert_eq!(
        r_media.headers().get("x-content-type-options").unwrap(),
        "nosniff"
    );
    Ok(())
}

#[tokio::test]
async fn xchat_crypto_full_roundtrip_and_libsodium_vectors() -> Result<()> {
    // 1. Cross-language vectors generated by Node.js libsodium-wrappers + node:crypto
    let b64 = base64::engine::general_purpose::STANDARD;
    let key = [0x42u8; 32];
    let expected_stream_plain = "Hello XChat from libsodium! ".repeat(80);
    let ts_stream_cipher = b64.decode(concat!(
        "CB41zubtMtBd1P4hIlmKwZTIiyxi3Dz+P3XNSP32+hAMxQQyj4wPmQ/Iv/8i5RMw",
        "CjH3tsLbhyYW33DGwbTaiwVkA+l5Fp1Kk++stcb/lM4tKSaZYXdHrhX5peKnn9NY",
        "VwlEdSJnTaQXPBDklBuJy3SQvELH/hoWyiLl8yK2C5k2laLB/yaosk/reVCz7QA8",
        "7bSm5CYaaJRIQTTPCeggtMFbNDS9xIbgSTXYGaVSo7qXV0QqAMhoiP9l8ERVgA+V",
        "lBNhRxQJAHOQLEvsZ9JaC/Ns42il17s/NMrnEBbSVmfp/Qi1+v2ofwt8/7faQbj/",
        "JeJ6xMxohgmpBCx4l7LHkbRUJPQlaL/Mqgt/WOqYYi2MlCUiyRG0CkTbIToey6vp",
        "TBwrPLqVshKWsVknwc9VmsrFvLCUft4WHGEmiQD1omilbhYQv1TCCdjSJYWDGL/E",
        "CurXS+lGZRwOo5xWUbS0/5GNd6gvMepRe51XSjreapcDTyzcV7/kQl58Pfr8tSzq",
        "wCtW1VVEMvTWenLjvr9JGn1FLiTIMQOi2h7bCIH4+2uDspwjfAGDpZNLdzjC4pu/",
        "9hvG3Hcm1su3txUEAm0llX0GWc6FobF3618Dq9ZB3j5KHn7LNekOsBCokCRgIocG",
        "jUhX7F0wdyCzOk06zFyprJ0finkAPh4vlx7qcEkttT6GH/+yIoTZWzTMXUq5EkS9",
        "65A9cyw2Q8LGK2GoOiwreY9mtdNkGjzC4sTMDc3TLotVCBHvgo+6OUX05lD6fYeg",
        "AACu7fUOfzTLL+7NIJKZWdJqMmEOvxoEbcnKPr/xDxm6RSSSIPgxa/fsxwQ6fFYa",
        "N/StNmdHFxTwHEsN9pIgM6ipMMNbfLQ81RE4UapjOyNfJsLWsLsb8dCxNrA2WwZx",
        "d884jUWp7VTXn8BQGCVFJGwbniuYDtkJ98H5zEdiDaei+UYXVvFYAx8RxGNFfDQn",
        "ZBeWL9gEIpz4zJCpNJcBJeWRFv1Ju40fVop3iv8xLaGBcXUJzUgiH3wgrmTATxOc",
        "b+r40ziHwaB3TbZ3d0HcypSwthfJEpoSp/u/Qui8Jslv7mwsKZegYtc+Sh2fwlwq",
        "KjFaqL1blFYUoqbgPrvSJK5zwGqNCd/SyvaCj/4WwiiFOy8mzP9HNKbnRLJhtJSq",
        "PqWRods6GlCwtJiT35Xs6SD28vUN9a6QM8Ovc1ybGJs5TEaAR3ueGnLN0fyOpexg",
        "rZIs0AZ+lDUPfnfmBd5cKGHHeA3ZUlqKM4AgLifgIybYDDtkY0YvKv0mvietbpyR",
        "eviAjReDrcJkZOoHlnloPyvMsyVssSR+BwbTaf+KD9EbTVK6yP5X52EhW3cCyr8Z",
        "bSOa9z+Szhii7DFaVqc6fLgzMds04CZj//s7Z1oCL9b8v2jXCO2eUu8gkbYQQJpg",
        "OzfhFUgl66ktqWZh/w/1tOS29jxGQcxbNMAy5LgU/7kpADm17sPfK0mdTvWeUX0e",
        "VmvvkESrXXlv7DplXUBHt4CN5D0nGNohSr5VTYDEzjzdO/Lh79BUerBvpEr7Whd9",
        "iRDg1aeZh9paWhsWOM66p9ijINAoT2Yy9vkIVIy0SbXNUNVwGETa7aNjoDIm7SbN",
        "DOzade52+fGSL9bLfI+3DrYl4VMAl0VE/A7/ejkIIZQ3IZl4QSIv8zfDKOuQvPUR",
        "BitBMUdd/qM0LapeIS/fe/Mq80MkkrSTbmG1gthYaS68G8mjE3Wj1zWm6et9FmXA",
        "Pa4wFKWYIJ87/jAvcyMeSTEF7yWlynBUVJZrvM6zqLryEKGR3YNFAxhv33TyAC89",
        "utK0arb+axV4TDzInq/FWZFFKT2jb3q77KAYu/mnWbOeRKcYeNlYqWLJtAN2InFz",
        "BSyck5e45SiW8qDweDRgxGfh2qVfZQrQ22+PgrKnc42iPjs3ZsRYDi4f/6u5KeBK",
        "mMcnfZIA3zkICrHa3mTIDKrxiwbSfHGiUd8PWhuU/Hi/lsM1iLVkPl6sD+H/iRZi",
        "ebitFLif2LOLmvCqM6ZD17T2i3YetVNPJZl+/ttQqKO2FtkJqGibTt7l0PLJRaKg",
        "a84vjiuM8jK9IRcE5qwizHjSeG+nQ6CIF6LFuPZGGXe7kE29JeIqTRp07SYvJLCW",
        "5YpPf6w/NfQHl2IHMXD7L5xPqIeDQflb2EsmQXyxuyCf/kmiXjT+LCQv+rxHUFs5",
        "64n+x7cgaVge/KQx38VxuTAh62LJm6T2GiMFPMXtk+kk8zkJAV+6o0ZBicgixJ32",
        "qcgzOECFVOfSw8YlzpF/xrdXjizhm8wdfitRdc2+GqkK60D3JwmYYb3YWtWUdJuW",
        "shf1ab5lFcwQ7aWsYHmnxYc7bCkBWfblm9K/dOFECmpMiJR6Q3SUQDNdjho7u5tu",
        "Kq2vOhCtdzyxSnMJ3NbSnSZqKO+lEp4/YLl50dnTwMD60Z5ibugWmkwzDf6Z2X9e",
        "P/NRcInNQxOie2FygdtSE4K9gm5dmZf4HxeBj+TgKDpZTLL8Qfwg/wX1hRe0oJZT",
        "Bmbi7NjaOTOs33U6ADIpxqgnhKBC9mx6eyPeAbu390JaXolNAKtDbRWN4YwTFt4j",
        "TklDGhRRHQbzq9VN2PiuDbMjCw1Be0A6lrS37kdZSFUpbRoHyhghZVrqWAhbWXdx",
        "HD/GTJElNi5ug6yzoAQtZWWdO+G5xVCaMAfEeq+FT/wf/lvFJrrMViaZtTkdZxeR",
        "adYYrOW+vffQnhnf+yinpGoLE7AXPczjZjITenb+4e7fN6PR/ML+NwTZ0aWWh3mn",
        "GTDGhp+bwumMwXzNTDDD0mPn4BgAj6TY8Q7EpzD/UdvHs7J/c+WTP6R1v0iUPHPB",
        "tdwiyYSN3MHYw1Q0HkwgbOeprjFaqEPwEy2Dliibp7ERstIELU9lSGC1kqvW+FGh",
        "WnYRe4umDbUHti66trwIYZs8CmLdxF/okJsFMDX9W0uDFJFXScpewKhTPqs1xE3G",
        "B69qpfx/t2wL3o/ZLVv26cgdePt5ZQtm0FMB2Mvq64dOgj1oS3SybY19SjrIP9Wk",
        "Sda5sGkJ6fsOBfIRUjUAbsZTP2NabiAOD8dp6M0bJbwu0q1pucnDIkNYXK/G41vx",
        "ychYKXQsPS95uCA="
    ))?;
    let decrypted_stream =
        decrypt_secret_stream(&ts_stream_cipher, &key).expect("libsodium stream decrypt");
    assert_eq!(decrypted_stream, expected_stream_plain.as_bytes());

    let ts_box = b64.decode("ERERERERERERERERERERERERERERERERhtYV4l5AyPGrsSHdaxaRRks4IEk2ry8UnrWAgApX0CM=")?;
    assert_eq!(
        decrypt_with_secretbox(&ts_box, &key).expect("libsodium secretbox decrypt"),
        b"secretbox-vector"
    );

    let rec_pem = "-----BEGIN PRIVATE KEY-----\nMIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgs/mJ9iRRnvEJ6XoU\nPcPulf1jdbDrO6PlnsCjcr/B+SihRANCAAQwnhR3pxqMyaDe9mChj5VvhbmUXg5M\nl5FAVVnvXRMn1/52hz6JwYIOyrNCYiclXqHPRLfX5LEtZMuyiNnRp04Q\n-----END PRIVATE KEY-----\n";
    let rec_sk = import_p256_secret_key(rec_pem)?;
    let ts_wrapped = b64.decode("BB5QhecF3xWfolwnPz8/YgxFYWbVwfBp0+gpRxTCgQPSBIc4Y9Yo+stdgmgOpt7Jl4bcJNucLd41F78O7QQBDOXyhbSczVAXJjYZ8q7StiQFtjhE/v4PPQhdmkRPP4fWaMzhc4FeIShge3WVqUKJ8vU=")?;
    let unwrapped = unwrap_conversation_key(&ts_wrapped, &rec_sk).expect("unwrap must succeed");
    assert_eq!(unwrapped, vec![0x77u8; 32]);

    // 2. Rust roundtrip: secretstream (empty + multi-chunk + tamper detection)
    for size in [0usize, 17, 1024, 3500] {
        let plain: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        let enc = encrypt_secret_stream(&plain, &key);
        assert_eq!(decrypt_secret_stream(&enc, &key).expect("stream roundtrip"), plain);
        let mut tampered = enc.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;
        assert!(decrypt_secret_stream(&tampered, &key).is_none());
    }

    // 2b. Reverse cross-verification: decrypt Rust encrypt_secret_stream output with real Node.js libsodium-wrappers
    if std::path::Path::new("node_modules/libsodium-wrappers").exists() {
        let plain: Vec<u8> = (0..3500).map(|i| (i % 251) as u8).collect();
        let enc = encrypt_secret_stream(&plain, &key);
        let enc_b64 = b64.encode(&enc);
        let key_hex = hex::encode(key);
        let script = r#"
const sodium = require('libsodium-wrappers');
(async () => {
  await sodium.ready;
  const key = Buffer.from(process.argv[1], 'hex');
  const payload = Buffer.from(process.argv[2], 'base64');
  const hdr = sodium.crypto_secretstream_xchacha20poly1305_HEADERBYTES;
  const ovh = sodium.crypto_secretstream_xchacha20poly1305_ABYTES;
  const state = sodium.crypto_secretstream_xchacha20poly1305_init_pull(payload.subarray(0, hdr), key);
  const chunkSize = 1024 + ovh;
  const out = [];
  for (let off = hdr; off < payload.length; off += chunkSize) {
    const chunk = payload.subarray(off, Math.min(off + chunkSize, payload.length));
    const res = sodium.crypto_secretstream_xchacha20poly1305_pull(state, chunk, null);
    if (!res) {
      console.error('pull failed at off=' + off + ' len=' + chunk.length + ' total=' + payload.length);
      process.exit(2);
    }
    out.push(Buffer.from(res.message));
  }
  process.stdout.write(Buffer.concat(out).toString('base64'));
})();
"#;
        let out = tokio::process::Command::new("node")
            .args(["-e", script, &key_hex, &enc_b64])
            .output()
            .await?;
        assert!(
            out.status.success(),
            "libsodium failed to decrypt Rust encrypt_secret_stream: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let decrypted = b64.decode(String::from_utf8_lossy(&out.stdout).trim())?;
        assert_eq!(decrypted, plain);
    }

    // 3. Rust secretbox roundtrip + tamper rejection
    let sb = encrypt_with_secretbox(b"hello xchat", &key)?;
    assert_eq!(
        decrypt_with_secretbox(&sb, &key).expect("secretbox roundtrip"),
        b"hello xchat"
    );
    let mut bad_sb = sb.clone();
    bad_sb[25] ^= 0xFF;
    assert!(decrypt_with_secretbox(&bad_sb, &key).is_none());

    // 4. Thrift + plaintext contents + edit + reaction + franking + ECDSA signature
    let mut tw = ThriftWriter::new();
    tw.write_string_field(1, "hello")
        .write_i32_field(2, -42)
        .write_stop();
    let decoded = decode_thrift_struct(&tw.into_bytes())?;
    assert_eq!(decoded.get(&1).and_then(ThriftValue::as_str).as_deref(), Some("hello"));
    assert_eq!(decoded.get(&2).and_then(ThriftValue::as_i64), Some(-42));

    let msg_text = "Check https://example.com/a?b=1 !";
    let url_entities = extract_url_entities(msg_text);
    assert_eq!(url_entities.len(), 1);
    let msg_bytes = encode_plaintext_message_contents(
        msg_text,
        &[],
        Some(&XChatReplyTarget {
            message_id: "m-1001".to_string(),
            sequence_id: "1001".to_string(),
            sender_id: Some("42".to_string()),
            sender_display_name: Some("Alice".to_string()),
            text: Some("orig".to_string()),
        }),
        &url_entities,
    );
    let parsed = decode_plaintext_message_contents(&msg_bytes).expect("decode plaintext");
    assert_eq!(parsed.text, msg_text);
    assert_eq!(parsed.reply_sequence_id.as_deref(), Some("1001"));
    assert_eq!(extract_url_entities("visit https://rkm.mx/abc.").len(), 1);

    let edit_bytes = encode_edit_contents(&XChatEditContents {
        target_sequence_id: Some("1001".to_string()),
        target_message_id: Some("m-1".to_string()),
        updated_text: "edited text".to_string(),
    });
    let edit_dec = decode_edit_contents(&edit_bytes).expect("decode edit");
    assert_eq!(edit_dec.updated_text, "edited text");

    let react_bytes = encode_reaction_contents(&XChatReactionContents {
        target_sequence_id: "1001".to_string(),
        emoji: "👍".to_string(),
        is_removal: false,
    });
    let react_dec = decode_reaction_contents(&react_bytes).expect("decode reaction");
    assert_eq!(react_dec.emoji, "👍");
    assert!(!react_dec.is_removal);

    let (ftag, fnonce) = build_franking_data(&msg_bytes, &key, "mid-1", "g123")?;
    assert_eq!(ftag.len(), 32);
    assert_eq!(fnonce.len(), 72);
    let ev_b64 = encode_message_create_event(&sb, "v1", Some((&ftag, &fnonce)), true);
    assert!(!ev_b64.is_empty());

    let sk = SecretKey::random(&mut rand::rngs::OsRng);
    let sig_b64 = sign_and_encode_message_event_signature("mid-1", "42", "g123", "v1", &sb, "pk1", &sk);
    assert!(!sig_b64.is_empty());

    // 5. SSRF protection, PNG probe, and disk media cache
    assert!(is_private_ip("127.0.0.1".parse().unwrap()));
    assert!(is_private_ip("10.0.0.5".parse().unwrap()));
    assert!(is_private_ip("192.168.1.1".parse().unwrap()));
    assert!(is_private_ip("::1".parse().unwrap()));
    assert!(!is_private_ip("8.8.8.8".parse().unwrap()));
    assert!(is_private_or_local_host("localhost"));
    assert!(is_private_or_local_host("service.local"));
    assert!(!is_private_or_local_host("example.com"));

    // Minimal valid 1x1 PNG header (IHDR width=1, height=1)
    let png = [
        0x89u8, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A,
        0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D', b'R',
        0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
        0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53, 0xDE,
    ];
    assert_eq!(probe_image_size(&png), Some((1, 1)));
    let dir = tempdir()?;
    let cached_token = store_xchat_media(dir.path(), &png).await?;
    assert_eq!(cached_token.len(), 32);
    assert!(dir.path().join(&cached_token).exists());
    Ok(())
}

#[tokio::test]
async fn twitter_group_client_ct0_rotation_and_messaging() -> Result<()> {
    let init_calls = Arc::new(Mutex::new(0u32));
    let send_calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let init_calls_c = Arc::clone(&init_calls);
    let send_calls_c = Arc::clone(&send_calls);

    let mock_x = axum::Router::new()
        .route(
            "/graphql/YAfk8zGqRyZoqxfpotxgLA/GetInitialXChatPageQuery",
            axum::routing::get(move |headers: axum::http::HeaderMap| {
                let calls = Arc::clone(&init_calls_c);
                async move {
                    let mut c = calls.lock().await;
                    *c += 1;
                    let ct0 = headers
                        .get("x-csrf-token")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if *c == 1 && ct0 == "stale-ct0" {
                        let mut resp_headers = axum::http::HeaderMap::new();
                        resp_headers.insert(
                            axum::http::header::SET_COOKIE,
                            axum::http::HeaderValue::from_static("ct0=rotated-ct0; Path=/; Secure"),
                        );
                        return (
                            StatusCode::FORBIDDEN,
                            resp_headers,
                            axum::Json(json!({ "errors": [{ "message": "Bad CSRF" }] })),
                        );
                    }
                    assert_eq!(ct0, "rotated-ct0");
                    (
                        StatusCode::OK,
                        axum::http::HeaderMap::new(),
                        axum::Json(json!({
                            "data": {
                                "get_initial_chat_page": {
                                    "items": [{
                                        "conversation_detail": {
                                            "__typename": "XChatGroupConversationDetail",
                                            "conversation_id": "g9001",
                                            "group_metadata": {
                                                "group_invite_details": { "group_name": "Rust测试群" }
                                            },
                                            "participants_results": [
                                                { "rest_id": "10001", "core": { "screen_name": "tietie_x", "name": "贴贴Bot" } }
                                            ]
                                        }
                                    }],
                                    "conversations": []
                                }
                            }
                        })),
                    )
                }
            }),
        )
        .route(
            "/graphql/TWRPP7gnKwV_R8-tE-Dd3Q/SendMessageCreateMutation",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                let sc = Arc::clone(&send_calls_c);
                async move {
                    sc.lock().await.push(body);
                    axum::Json(json!({ "data": { "xchat_send_create_message_event": {} } }))
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_x).await;
    });

    let signing_pem = "-----BEGIN PRIVATE KEY-----\nMIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgW9VqvwCMPCdEljUS\nItUO/owLU/v8dag8ZbzUAHUPPpOhRANCAATUH6gXxnf76ZvGklLX0OqoQJ/lNP/B\n8ECByW+eFOu7xxpHa2kdvV/pafAGkF2yly8daYr5+mRiWevn2l7NuLls\n-----END PRIVATE KEY-----\n";
    let mut conv_keys = std::collections::HashMap::new();
    conv_keys.insert(
        "g9001".to_string(),
        TwitterConversationKey {
            key: hex::encode([0x55u8; 32]),
            version: "1".to_string(),
        },
    );
    let cfg = TwitterConfig {
        username: "tietie_x".to_string(),
        auth_token: "auth-tok".to_string(),
        ct0: "stale-ct0".to_string(),
        signing_private_key: signing_pem.to_string(),
        public_key_version: "1".to_string(),
        conversation_keys: conv_keys,
        poll_interval_ms: Some(60_000),
        ..Default::default()
    };

    let dir = tempdir()?;
    let client = TwitterGroupClient::with_endpoints(
        cfg,
        "贴贴 Bot".to_string(),
        "https://bot.test".to_string(),
        dir.path().to_path_buf(),
        format!("http://127.0.0.1:{port}/graphql"),
        format!("http://127.0.0.1:{port}/ton"),
        format!("http://127.0.0.1:{port}/dl"),
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    client.start(tx).await?;
    assert_eq!(*init_calls.lock().await, 2);
    assert_eq!(client.get_chat_title("g9001").await?.as_deref(), Some("Rust测试群"));

    let sent = client
        .send_message(MessageToSend {
            client_name: "twitter".to_string(),
            chat_id: "g9001".to_string(),
            text: "hello from rust".to_string(),
            ..Default::default()
        })
        .await?;
    assert_eq!(sent.chat_id, "g9001");
    assert_eq!(send_calls.lock().await.len(), 1);

    client.stop().await?;
    srv.abort();
    Ok(())
}

#[tokio::test]
async fn matrix_client_reactions_429_kicked_and_mxc_proxy() -> Result<()> {
    let send_attempts = Arc::new(Mutex::new(0u32));
    let reaction_posts = Arc::new(Mutex::new(0u32));
    let redact_posts = Arc::new(Mutex::new(0u32));
    let send_c = Arc::clone(&send_attempts);
    let react_c = Arc::clone(&reaction_posts);
    let redact_c = Arc::clone(&redact_posts);

    let mock_mx = axum::Router::new()
        .route(
            "/_matrix/client/v3/rooms/{room}/send/m.room.message/{txn}",
            axum::routing::put(move || {
                let s = Arc::clone(&send_c);
                async move {
                    let mut n = s.lock().await;
                    *n += 1;
                    if *n == 1 {
                        return (
                            StatusCode::TOO_MANY_REQUESTS,
                            axum::Json(json!({
                                "errcode": "M_LIMIT_EXCEEDED",
                                "error": "Too Many Requests",
                                "retry_after_ms": 200
                            })),
                        );
                    }
                    (StatusCode::OK, axum::Json(json!({ "event_id": "$ev1" })))
                }
            }),
        )
        .route(
            "/_matrix/client/v3/rooms/{room}/send/m.reaction/{txn}",
            axum::routing::put(move || {
                let r = Arc::clone(&react_c);
                async move {
                    let mut n = r.lock().await;
                    *n += 1;
                    (StatusCode::OK, axum::Json(json!({ "event_id": format!("$react-{}", *n) })))
                }
            }),
        )
        .route(
            "/_matrix/client/v3/rooms/{room}/redact/{ev}/{txn}",
            axum::routing::put(move || {
                let rd = Arc::clone(&redact_c);
                async move {
                    *rd.lock().await += 1;
                    (StatusCode::OK, axum::Json(json!({ "event_id": "$redacted" })))
                }
            }),
        )
        .route(
            "/_matrix/client/v3/joined_rooms",
            axum::routing::get(|| async {
                axum::Json(json!({ "joined_rooms": ["!alive:example.org"] }))
            }),
        )
        .route(
            "/_matrix/client/v1/media/download/{server}/{id}",
            axum::routing::get(|| async {
                (
                    [(axum::http::header::CONTENT_TYPE, "image/png")],
                    vec![0x89u8, 0x50, 0x4E, 0x47],
                )
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_mx).await;
    });

    let dir = tempdir()?;
    let mx = MatrixUserBotClient::new(
        format!("http://127.0.0.1:{port}"),
        "mx-token".to_string(),
        "https://bot.test".to_string(),
        dir.path().join("mx.json"),
    );

    // 429 retry succeeds on 2nd attempt
    let msg = mx
        .send_message(MessageToSend {
            client_name: "matrix".to_string(),
            chat_id: "!alive:example.org".to_string(),
            text: "hi".to_string(),
            ..Default::default()
        })
        .await?;
    assert_eq!(msg.message_id, "$ev1");
    assert_eq!(*send_attempts.lock().await, 2);

    // Reaction refcounting prevents M_DUPLICATE_ANNOTATION and only redacts on final retract
    mx.apply_reaction(GenericMessageReaction {
        client_name: "matrix".to_string(),
        chat_id: "!alive:example.org".to_string(),
        message_id: "$ev1".to_string(),
        user_id: Some("u1".to_string()),
        reaction: "🔥".to_string(),
        ..Default::default()
    })
    .await?;
    mx.apply_reaction(GenericMessageReaction {
        client_name: "matrix".to_string(),
        chat_id: "!alive:example.org".to_string(),
        message_id: "$ev1".to_string(),
        user_id: Some("u2".to_string()),
        reaction: "🔥".to_string(),
        ..Default::default()
    })
    .await?;
    assert_eq!(*reaction_posts.lock().await, 1);

    mx.apply_reaction(GenericMessageReaction {
        client_name: "matrix".to_string(),
        chat_id: "!alive:example.org".to_string(),
        message_id: "$ev1".to_string(),
        user_id: Some("u1".to_string()),
        reaction: "🔥".to_string(),
        is_retracted: Some(true),
        ..Default::default()
    })
    .await?;
    assert_eq!(*redact_posts.lock().await, 0);

    mx.apply_reaction(GenericMessageReaction {
        client_name: "matrix".to_string(),
        chat_id: "!alive:example.org".to_string(),
        message_id: "$ev1".to_string(),
        user_id: Some("u2".to_string()),
        reaction: "🔥".to_string(),
        is_retracted: Some(true),
        ..Default::default()
    })
    .await?;
    assert_eq!(*redact_posts.lock().await, 1);

    // Kicked error detection & verification
    let forbidden: anyhow::Error = MatrixApiError {
        status_code: 403,
        errcode: "M_FORBIDDEN".to_string(),
        error: "User not in room".to_string(),
        retry_after_ms: None,
    }
    .into();
    assert!(mx.is_possibly_kicked_error(&forbidden));
    assert!(mx.verify_removed_from_chat("!kicked:example.org", &forbidden).await);
    assert!(!mx.verify_removed_from_chat("!alive:example.org", &forbidden).await);

    // HTTP /mxc/{server}/{id} proxy route
    let db = Database::open(dir.path().join("mx.db"))?;
    db.init_all().await?;
    let router = build_router(ServerState {
        config: Arc::new(AppConfig::default()),
        db,
        telegram: None,
        matrix: Some(mx),
        matrix_federation: None,
        clients: None,
        log_sink: None,
        xchat_cache_dir: dir.path().join("xmedia"),
        http: reqwest::Client::new(),
        update_options: None,
    });
    let r_mxc = call_router(
        router,
        Request::builder()
            .uri("/mxc/example.org/media123")
            .body(Body::empty())?,
    )
    .await;
    assert_eq!(r_mxc.status(), StatusCode::OK);
    assert_eq!(r_mxc.headers().get("content-type").unwrap(), "image/png");

    srv.abort();
    Ok(())
}

#[tokio::test]
async fn discord_clients_parsing_kicked_and_rest() -> Result<()> {
    assert_eq!(convert_discord_message(r"a\b"), "ab");
    assert_eq!(
        convert_discord_message(":arrow_left: Irumiri 跑掉喵 ~"),
        "⬅️ Irumiri 跑掉喵 ~"
    );
    assert_eq!(
        convert_discord_message(":arrow_right: lordpush 来啦喵 ~"),
        "➡️ lordpush 来啦喵 ~"
    );
    assert_eq!(
        convert_discord_message(":keyboard: AzurDream07 回来了喵"),
        "⌨️ AzurDream07 回来了喵"
    );
    assert_eq!(
        convert_discord_message(":person_walking: AzurDream07 暂时离开了..."),
        "🚶 AzurDream07 暂时离开了..."
    );
    assert_eq!(
        convert_discord_message(":medal: :sports_medal: :skull: :skeleton:"),
        "🏅 🏅 💀 💀"
    );
    assert_eq!(
        convert_discord_message("<:arrow_left:123456789> :not_a_real_emoji: :smile:"),
        "<:arrow_left:123456789> :not_a_real_emoji: :smile:"
    );
    let media = extract_discord_media(&[json!({
        "url": "https://cdn.discordapp.com/a.png",
        "content_type": "image/png",
        "size": 1234
    })])
    .expect("single attachment extracted");
    assert_eq!(media.media_type, MediaType::Photo);

    let sent_payloads = Arc::new(Mutex::new(Vec::<Value>::new()));
    let sp = Arc::clone(&sent_payloads);
    let interaction_payloads = Arc::new(Mutex::new(Vec::<Value>::new()));
    let ip = Arc::clone(&interaction_payloads);
    let mock_dc = axum::Router::new()
        .route(
            "/channels/{id}/messages",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                let s = Arc::clone(&sp);
                async move {
                    s.lock().await.push(body);
                    axum::Json(json!({ "id": "999", "content": "[空消息]" }))
                }
            }),
        )
        .route(
            "/channels/{id}",
            axum::routing::get(|axum::extract::Path(id): axum::extract::Path<String>| async move {
                if id == "403chan" {
                    return (
                        StatusCode::FORBIDDEN,
                        axum::Json(json!({ "code": 50001, "message": "Missing Access" })),
                    );
                }
                (
                    StatusCode::OK,
                    axum::Json(json!({
                        "id": id,
                        "guild_id": "287149539822141441",
                        "name": "general"
                    })),
                )
            }),
        )
        .route(
            "/guilds/{gid}/application-command-index",
            axum::routing::get(|| async {
                axum::Json(json!({
                    "application_commands": [
                        {
                            "id": "1550664425512632353",
                            "type": 1,
                            "application_id": "287174051095642122",
                            "guild_id": "287149539822141441",
                            "version": "1550664425512632359",
                            "name": "list",
                            "options": [{ "type": 3, "name": "group", "required": false }],
                            "integration_types": [0]
                        },
                        {
                            "id": "1550664425512632350",
                            "type": 1,
                            "application_id": "287174051095642122",
                            "guild_id": "287149539822141441",
                            "version": "1550664425512632356",
                            "name": "msg",
                            "options": [
                                { "type": 3, "name": "username", "required": true },
                                { "type": 3, "name": "message", "required": true }
                            ]
                        },
                        {
                            "id": "1550664425512632399",
                            "type": 1,
                            "application_id": "287174051095642122",
                            "guild_id": "287149539822141441",
                            "version": "1550664425512632400",
                            "name": "role",
                            "options": [
                                {
                                    "type": 1,
                                    "name": "add",
                                    "options": [
                                        { "type": 3, "name": "target", "required": true },
                                        { "type": 4, "name": "level", "required": false }
                                    ]
                                }
                            ]
                        },
                        {
                            "id": "9990001",
                            "type": 1,
                            "application_id": "8880001",
                            "version": "9990002",
                            "name": "ping",
                            "options": []
                        }
                    ]
                }))
            }),
        )
        .route(
            "/interactions",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                let store = Arc::clone(&ip);
                async move {
                    // Simulate Discord rejecting guild-scoped commands that omit data.guild_id with code 10005
                    let cmd_has_guild = body
                        .pointer("/data/application_command/guild_id")
                        .and_then(|v| v.as_str())
                        .is_some();
                    let data_has_guild = body
                        .pointer("/data/guild_id")
                        .and_then(|v| v.as_str())
                        .is_some();
                    if cmd_has_guild && !data_has_guild {
                        return (
                            StatusCode::BAD_REQUEST,
                            axum::Json(json!({ "code": 10005, "message": "Unknown Integration" })),
                        );
                    }
                    store.lock().await.push(body);
                    (StatusCode::NO_CONTENT, axum::Json(Value::Null))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_dc).await;
    });

    let dc = DiscordUserBotClient::with_api_base(
        "user-tok".to_string(),
        "user".to_string(),
        format!("http://127.0.0.1:{port}"),
    );
    let sent = dc
        .send_message(MessageToSend {
            client_name: "discord".to_string(),
            chat_id: "12345".to_string(),
            text: "   ".to_string(),
            ..Default::default()
        })
        .await?;
    assert_eq!(sent.message_id, "999");
    assert_eq!(sent_payloads.lock().await[0]["content"], "[空消息]");
    assert_eq!(dc.get_chat_title("12345").await?.as_deref(), Some("#general"));

    let err_50001: anyhow::Error = DiscordUserApiError {
        status: 403,
        body: "Missing Access".to_string(),
        code: Some(50001),
    }
    .into();
    let err_50013: anyhow::Error = DiscordUserApiError {
        status: 403,
        body: "Missing Permissions".to_string(),
        code: Some(50013),
    }
    .into();
    assert!(dc.is_possibly_kicked_error(&err_50001));
    assert!(!dc.is_possibly_kicked_error(&err_50013));
    assert!(dc.verify_removed_from_chat("403chan", &err_50001).await);
    assert!(!dc.verify_removed_from_chat("12345", &err_50001).await);

    // Bridged command forwarding to other Discord bots:
    // 1. Guild-scoped /list must populate data.guild_id (falls back to GET channels/{id} when guild cache is cold)
    dc.call_other_bot_command("/list", "12345").await?;
    // 2. Multi-word trailing string option (/msg Steve hello world!) keeps all words
    dc.call_other_bot_command("/msg Steve hello world!", "12345")
        .await?;
    // 3. Subcommand with typed integer option
    dc.call_other_bot_command("/role add admin 42", "12345")
        .await?;
    // 4. Global command without command.guild_id omits data.guild_id
    dc.call_other_bot_command("/ping", "12345").await?;

    let interactions = interaction_payloads.lock().await;
    assert_eq!(interactions.len(), 4);
    assert_eq!(interactions[0]["data"]["name"], "list");
    assert_eq!(interactions[0]["data"]["guild_id"], "287149539822141441");
    assert_eq!(interactions[0]["analytics_location"], "slash_ui");
    assert_eq!(
        interactions[1]["data"]["options"],
        json!([
            { "type": 3, "name": "username", "value": "Steve" },
            { "type": 3, "name": "message", "value": "hello world!" }
        ])
    );
    assert_eq!(
        interactions[2]["data"]["options"],
        json!([{
            "type": 1,
            "name": "add",
            "options": [
                { "type": 3, "name": "target", "value": "admin" },
                { "type": 4, "name": "level", "value": 42 }
            ]
        }])
    );
    assert_eq!(interactions[3]["data"]["name"], "ping");
    assert!(interactions[3]["data"].get("guild_id").is_none());
    drop(interactions);

    let dir = tempdir()?;
    let db = Database::open(dir.path().join("dcb.db"))?;
    db.init_all().await?;
    let dcb = DiscordBotClient::new("tok".into(), "cid".into(), "贴贴 Bot".into(), db);
    let bot_50001: anyhow::Error = DiscordBotApiError {
        status: 403,
        code: Some(50001),
        message: "Missing Access".into(),
    }
    .into();
    let bot_50013: anyhow::Error = DiscordBotApiError {
        status: 403,
        code: Some(50013),
        message: "Missing Permissions".into(),
    }
    .into();
    assert!(dcb.is_possibly_kicked_error(&bot_50001));
    assert!(!dcb.is_possibly_kicked_error(&bot_50013));

    // Confirm edit_message signature compiles cleanly
    let _edit = MessageToEdit {
        client_name: "discord".to_string(),
        chat_id: "12345".to_string(),
        message_id: "999".to_string(),
        text: "updated".to_string(),
        ..Default::default()
    };

    srv.abort();
    Ok(())
}

#[tokio::test]
async fn remaining_five_commands_and_github_webhook() -> Result<()> {
    let dir = tempdir()?;
    let db = Database::open(dir.path().join("cmds.db"))?;
    db.init_all().await?;

    let tg_calls = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
    let tc = Arc::clone(&tg_calls);
    let mock_tg = axum::Router::new().route(
        "/bottg-tok/{method}",
        axum::routing::post(
            move |axum::extract::Path(method): axum::extract::Path<String>,
                  axum::Json(payload): axum::Json<Value>| {
                let calls = Arc::clone(&tc);
                async move {
                    calls.lock().await.push((method.clone(), payload));
                    let res = match method.as_str() {
                        "getChatMember" => json!({ "status": "member", "tag": "贴贴大师" }),
                        "getChatAdministrators" => json!([{ "user": { "id": 100 } }]),
                        "setChatMemberTag" => json!(true),
                        "sendMediaGroup" => json!([{ "message_id": 55 }]),
                        _ => json!({ "message_id": 10, "chat": { "id": 1 } }),
                    };
                    axum::Json(json!({ "ok": true, "result": res }))
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let tg_srv = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_tg).await;
    });

    let tg = TelegramBotClient::with_api_root(
        "tg-tok".to_string(),
        format!("http://127.0.0.1:{port}"),
        "https://bot.test".to_string(),
        db.clone(),
    );
    let clients = ClientSet::new(db.clone(), None);
    let mock_mx = MockClient::new("matrix");
    let mock_tg_sink = MockClient::new("telegram");
    clients.register_client(mock_mx.clone()).await;
    clients.register_client(mock_tg_sink.clone()).await;

    // Create a temporary JS commands directory with custom schemas, npm-style local package,
    // slash commands, aliases, general message hooks, all-message hooks, and unknown-slash (non-ASCII tietie) hooks.
    let js_dir = dir.path().join("custom_commands");
    std::fs::create_dir_all(js_dir.join("node_modules/fake-pkg"))?;
    std::fs::write(
        js_dir.join("node_modules/fake-pkg/index.js"),
        "exports.double = (n) => n * 2;\n",
    )?;
    std::fs::write(
        js_dir.join("s.js"),
        r#"
exports.USAGE = 'save/send sticker';
exports.schema = 'CREATE TABLE IF NOT EXISTS stickers (id INTEGER PRIMARY KEY, user_id TEXT NOT NULL, client_name TEXT NOT NULL, name TEXT NOT NULL, telegram_file_id TEXT NOT NULL, UNIQUE(user_id, client_name, name));';
exports.handleSlashCommand = async (ctx, message) => {
  const name = message.text.trim().split(/\s+/).slice(1).join(' ').trim();
  message.disableBridging = true;
  const media = (message.messageReplied?.bridgedMessage ?? message.messageReplied)?.media;
  if (media?.type === 'sticker' && media.telegramFileId) {
    ctx.db.run('INSERT OR REPLACE INTO stickers (user_id, client_name, name, telegram_file_id) VALUES (?, ?, ?, ?)', message.userId, message.clientName, name, media.telegramFileId);
    return `saved ${name}`;
  }
  const row = ctx.db.get('SELECT telegram_file_id FROM stickers WHERE user_id = ? AND client_name = ? AND name = ?', message.userId, message.clientName, name);
  if (!row) return 'not found';
  await ctx.sendBotMessage({
    clientName: message.clientName, chatId: message.chatId, text: 'Alice', disableBridging: true,
    media: { type: 'sticker', url: '', thumbnail: null, mimeType: 'image/jpeg', size: 0, width: null, height: null, telegramFileId: row.telegram_file_id, isAnimation: null },
  });
};
"#,
    )?;
    std::fs::write(
        js_dir.join("set_video.js"),
        r#"
exports.USAGE = 'bind video command';
exports.schema = 'CREATE TABLE IF NOT EXISTS video_reply (id INTEGER PRIMARY KEY, group_id TEXT NOT NULL, command TEXT NOT NULL, video_id TEXT NOT NULL, client_name TEXT NOT NULL);';
exports.handleUnknownSlash = async (ctx, cmd, message) => {
  const row = ctx.db.get('SELECT video_id FROM video_reply WHERE client_name = ? AND group_id = ? AND command = ?', message.clientName, message.chatId, cmd);
  if (!row) return false;
  await ctx.sendBotMessage({
    clientName: message.clientName, chatId: message.chatId, text: '', messageIdReplied: message.messageId,
    media: { type: 'video', url: row.video_id, thumbnail: null, mimeType: 'video/mp4', size: 0, width: null, height: null, telegramFileId: null, isAnimation: null },
  });
  return true;
};
exports.handleSlashCommand = async (ctx, message) => {
  const cmd = message.text.trim().split(/\s+/)[1];
  if (!cmd || message.messageReplied?.media?.type !== 'video') return 'bad';
  ctx.db.run('INSERT INTO video_reply (client_name, group_id, command, video_id) VALUES (?, ?, ?, ?)', message.clientName, message.chatId, cmd, message.messageReplied.media.url);
  return 'OK';
};
"#,
    )?;
    std::fs::write(
        js_dir.join("update.js"),
        r#"
exports.USAGE = 'toggle update notifications';
exports.aliases = ['update_receiver'];
exports.handleSlashCommand = async (ctx, message) => {
  const val = message.text.trim().split(/\s+/)[1] === 'on' ? 1 : 0;
  ctx.db.run('INSERT INTO update_receiver (client_name, chat_id, enabled) VALUES (?, ?, ?)', message.clientName, message.chatId, val);
  return 'updated';
};
"#,
    )?;
    std::fs::write(
        js_dir.join("isrust.js"),
        r#"
const pkg = require('fake-pkg');
exports.USAGE = 'probe rust engine';
exports.handleSlashCommand = async () => `Yes, I am on Rust. (${pkg.double(21)})`;
"#,
    )?;
    std::fs::write(
        js_dir.join("live.js"),
        r#"
exports.USAGE = 'view telegram live photo';
exports.handleSlashCommand = async (ctx, message) => {
  const live = message.messageReplied?.platformMessage?.live_photo;
  const photoId = live?.photo?.slice(-1)[0]?.file_id;
  if (!live || !photoId || !live.file_id) return 'no live';
  await ctx.telegram.callApi('sendMediaGroup', {
    chat_id: message.chatId,
    media: [{ type: 'photo', media: photoId }, { type: 'video', media: live.file_id }],
  });
};
"#,
    )?;
    std::fs::write(
        js_dir.join("tag.js"),
        r#"
exports.USAGE = 'view or set member tag';
exports.handleSlashCommand = async (ctx, message) => {
  const newTag = message.text.trim().replace(/^\S*\s*/, '');
  const uid = Number(message.userIdReplied || message.userId);
  const isSelf = String(uid) === String(message.userId);
  if (newTag) {
    if (!isSelf) {
      const admins = await ctx.telegram.callApi('getChatAdministrators', { chat_id: message.chatId });
      if (!admins.some((a) => String(a.user.id) === String(message.userId))) return '只有管理员可以更改别人的头衔。';
    }
    await ctx.telegram.callApi('setChatMemberTag', { chat_id: message.chatId, user_id: uid, tag: newTag });
    return;
  }
  const m = await ctx.telegram.callApi('getChatMember', { chat_id: message.chatId, user_id: uid });
  return `目前的头衔是 ${m.tag || m.custom_title}。`;
};
"#,
    )?;
    std::fs::write(
        js_dir.join("tietie.js"),
        r#"
exports.USAGE = 'non-ASCII tietie';
exports.handleUnknownSlash = async (ctx, cmd, message) => {
  if (!/[\u2E00-\uFFFF]/.test(cmd)) return false;
  await ctx.sendBotMessage({
    clientName: message.clientName, chatId: message.chatId,
    text: `${message.userDisplayName || 'Someone'} ${cmd}了 自己！`,
  });
  return true;
};
"#,
    )?;
    // Verify CLI override resolution
    assert_eq!(
        resolve_commands_dir(&["--commands-dir".to_string(), js_dir.to_string_lossy().to_string()], dir.path()),
        js_dir
    );
    assert_eq!(resolve_commands_dir(&[], dir.path()), dir.path().join("commands"));

    let config = Arc::new(AppConfig::default());
    let js_runtime = JsCommandRuntime::start(
        &js_dir,
        db.clone(),
        Arc::clone(&config),
        clients.clone(),
        Some(Arc::clone(&tg)),
    )
    .await?
    .expect("JS command runtime should start");

    let combined_specs = all_command_specs(Some(&js_runtime));
    assert!(combined_specs.iter().any(|s| s.command == "bridge"));
    assert!(combined_specs.iter().any(|s| s.command == "puppet"));
    assert!(combined_specs.iter().any(|s| s.command == "isrust"));
    assert!(combined_specs.iter().any(|s| s.command == "tietie"));
    assert!(!combined_specs.iter().any(|s| s.command == "eat"));

    let ctx = CommandContext {
        config,
        db: db.clone(),
        clients: clients.clone(),
        telegram: Some(tg),
        http: reqwest::Client::new(),
        js_commands: Some(js_runtime),
    };

    // 1. JS /s save & send on matrix (custom DB schema + disableBridging)
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!r:m".to_string(),
            message_id: "m1".to_string(),
            user_id: "u1".to_string(),
            user_display_name: Some("Alice".to_string()),
            text: "/s cat".to_string(),
            message_replied: Some(Box::new(GenericMessage {
                media: Some(GenericMedia {
                    media_type: MediaType::Sticker,
                    url: "https://bot.test/f/x.webp".to_string(),
                    thumbnail: None,
                    mime_type: "image/webp".to_string(),
                    filename: None,
                    size: 10,
                    width: None,
                    height: None,
                    telegram_file_id: Some("tg-sticker-42".to_string()),
                    is_animation: None,
                    raw_data: None,
                }),
                ..Default::default()
            })),
            ..Default::default()
        },
    )
    .await;
    assert!(mock_mx.sent.lock().await.iter().any(|m| m.text == "saved cat"));

    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!r:m".to_string(),
            message_id: "m2".to_string(),
            user_id: "u1".to_string(),
            user_display_name: Some("Alice".to_string()),
            text: "/s cat".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert!(mock_mx
        .sent
        .lock()
        .await
        .iter()
        .any(|m| m.media.as_ref().and_then(|x| x.telegram_file_id.as_deref()) == Some("tg-sticker-42")));

    // 2. JS /set_video & unknown-slash /dance + non-ASCII /贴贴
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!r:m".to_string(),
            message_id: "m3".to_string(),
            user_id: "u1".to_string(),
            text: "/set_video dance".to_string(),
            message_replied: Some(Box::new(GenericMessage {
                media: Some(GenericMedia {
                    media_type: MediaType::Video,
                    url: "https://bot.test/v.mp4".to_string(),
                    thumbnail: None,
                    mime_type: "video/mp4".to_string(),
                    filename: None,
                    size: 100,
                    width: None,
                    height: None,
                    telegram_file_id: None,
                    is_animation: None,
                    raw_data: None,
                }),
                ..Default::default()
            })),
            ..Default::default()
        },
    )
    .await;
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!r:m".to_string(),
            message_id: "m4".to_string(),
            user_id: "u1".to_string(),
            text: "/dance".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert!(mock_mx
        .sent
        .lock()
        .await
        .iter()
        .any(|m| m.media.as_ref().map(|x| x.url.as_str()) == Some("https://bot.test/v.mp4")));

    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!r:m".to_string(),
            message_id: "m4b".to_string(),
            user_id: "u1".to_string(),
            user_display_name: Some("Alice".to_string()),
            text: "/贴贴".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert!(mock_mx
        .sent
        .lock()
        .await
        .iter()
        .any(|m| m.text == "Alice 贴贴了 自己！"));

    // 3. JS /update_receiver alias -> shared SQLite update_receiver table & /isrust using npm package
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!r:m".to_string(),
            message_id: "m5".to_string(),
            user_id: "u1".to_string(),
            text: "/update_receiver on".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert!(db.is_update_receiver_enabled("matrix", "!r:m").await?);

    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!r:m".to_string(),
            message_id: "m5b".to_string(),
            user_id: "u1".to_string(),
            text: "/isrust".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert!(mock_mx
        .sent
        .lock()
        .await
        .iter()
        .any(|m| m.text == "Yes, I am on Rust. (42)"));

    // 4. /live sends Telegram sendMediaGroup
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-1001".to_string(),
            message_id: "77".to_string(),
            user_id: "100".to_string(),
            text: "/live".to_string(),
            message_replied: Some(Box::new(GenericMessage {
                platform_message: Some(json!({
                    "live_photo": {
                        "file_id": "vid-1",
                        "photo": [{ "file_id": "pho-1" }]
                    }
                })),
                ..Default::default()
            })),
            ..Default::default()
        },
    )
    .await;
    assert!(tg_calls.lock().await.iter().any(|(m, _)| m == "sendMediaGroup"));

    // 5. /tag read & non-admin guard & self-tag update
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-1001".to_string(),
            message_id: "78".to_string(),
            user_id: "100".to_string(),
            text: "/tag".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert!(mock_tg_sink
        .sent
        .lock()
        .await
        .iter()
        .any(|m| m.text.contains("贴贴大师")));

    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-1001".to_string(),
            message_id: "79".to_string(),
            user_id: "200".to_string(),
            user_id_replied: Some("100".to_string()),
            user_name_replied: Some("Bob".to_string()),
            text: "/tag 新头衔".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert!(mock_tg_sink
        .sent
        .lock()
        .await
        .iter()
        .any(|m| m.text.contains("只有管理员")));

    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-1001".to_string(),
            message_id: "80".to_string(),
            user_id: "100".to_string(),
            text: "/tag 自己新头衔".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert!(tg_calls.lock().await.iter().any(|(m, _)| m == "setChatMemberTag"));

    // 6. POST /github-webhook waits for GitHub Actions -> streams step progress -> verifies artifact -> replaces binary -> restarts
    let repo_dir = std::env::current_dir()?;
    let branch_out = tokio::process::Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(&repo_dir)
        .output()
        .await?;
    let branch = String::from_utf8_lossy(&branch_out.stdout).trim().to_string();
    let head_sha = "abcdef1234567890abcdef1234567890abcdef12";
    let new_binary = b"\x7fELF-fake-rust-release-binary-v2".to_vec();
    let new_sha = {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(&new_binary);
        hex::encode(h.finalize())
    };
    let target_bin = dir.path().join("tietie-bot");
    std::fs::write(&target_bin, b"\x7fELF-old-binary")?;

    let poll_count = Arc::new(Mutex::new(0u32));
    let poll_c = Arc::clone(&poll_count);
    let slug = branch_slug(&branch);
    let new_bin_c = new_binary.clone();
    let new_sha_c = new_sha.clone();
    let mock_gh = axum::Router::new()
        .route(
            "/repos/rikumi/tietie-bot/actions/workflows/build.yml/runs",
            axum::routing::get(move || {
                let pc = Arc::clone(&poll_c);
                async move {
                    let mut n = pc.lock().await;
                    *n += 1;
                    let run = match *n {
                        1 => json!({ "id": 101, "status": "queued", "conclusion": null, "html_url": "https://github.com/rikumi/tietie-bot/actions/runs/101" }),
                        2 => json!({ "id": 101, "status": "in_progress", "conclusion": null, "html_url": "https://github.com/rikumi/tietie-bot/actions/runs/101" }),
                        _ => json!({ "id": 101, "status": "completed", "conclusion": "success", "html_url": "https://github.com/rikumi/tietie-bot/actions/runs/101" }),
                    };
                    axum::Json(json!({ "workflow_runs": [run] }))
                }
            }),
        )
        .route(
            "/repos/rikumi/tietie-bot/actions/runs/101/jobs",
            axum::routing::get(|| async {
                axum::Json(json!({
                    "jobs": [{
                        "steps": [
                            { "name": "Checkout repository", "status": "completed", "conclusion": "success" },
                            { "name": "Build release binary", "status": "in_progress", "conclusion": null }
                        ]
                    }]
                }))
            }),
        )
        .route(
            &format!("/rikumi/tietie-bot/releases/download/ci-{slug}/metadata.json"),
            axum::routing::get(move || {
                let s = new_sha_c.clone();
                async move {
                    axum::Json(json!({
                        "commit_sha": head_sha,
                        "asset_name": "tietie-bot-linux-x86_64",
                        "binary_sha256": s
                    }))
                }
            }),
        )
        .route(
            &format!("/rikumi/tietie-bot/releases/download/ci-{slug}/tietie-bot-linux-x86_64"),
            axum::routing::get(move || {
                let b = new_bin_c.clone();
                async move { b }
            }),
        );
    let gh_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let gh_port = gh_listener.local_addr()?.port();
    let gh_srv = tokio::spawn(async move {
        let _ = axum::serve(gh_listener, mock_gh).await;
    });

    let restarted = Arc::new(AtomicBool::new(false));
    let restarted_c = Arc::clone(&restarted);
    let update_opts = UpdateOptions {
        repo_dir,
        target_binary: target_bin.clone(),
        github_api_base: format!("http://127.0.0.1:{gh_port}"),
        github_release_base: format!("http://127.0.0.1:{gh_port}"),
        workflow_file: "build.yml".to_string(),
        github_token: None,
        pull_cmd: vec!["true".to_string()],
        poll_interval: Duration::from_millis(10),
        actions_timeout: Duration::from_secs(10),
        edit_throttle: Duration::from_millis(0),
        restart_delay: Duration::from_millis(0),
        verify_elf_magic: true,
        restart_hook: Some(Arc::new(move || {
            restarted_c.store(true, Ordering::SeqCst);
        })),
        enforce_singleton: false,
    };

    let router = build_router(ServerState {
        config: Arc::new(AppConfig::default()),
        db,
        telegram: None,
        matrix: None,
        matrix_federation: None,
        clients: Some(clients),
        log_sink: None,
        xchat_cache_dir: dir.path().join("xmedia"),
        http: reqwest::Client::new(),
        update_options: Some(update_opts),
    });
    let wh_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let wh_port = wh_listener.local_addr()?.port();
    let wh_srv = tokio::spawn(async move {
        let _ = axum::serve(wh_listener, router).await;
    });

    let resp = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{wh_port}/github-webhook"))
        .header("x-github-event", "push")
        .json(&json!({
            "ref": format!("refs/heads/{branch}"),
            "after": head_sha,
            "repository": { "full_name": "rikumi/tietie-bot" },
            "head_commit": { "id": head_sha, "message": "feat: rust rewrite" },
            "commits": [{ "message": "feat: rust rewrite\ndetails" }]
        }))
        .send()
        .await?;
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    for _ in 0..80 {
        if restarted.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(restarted.load(Ordering::SeqCst));
    assert_eq!(std::fs::read(&target_bin)?, new_binary);
    assert!(mock_mx.sent.lock().await.iter().any(|m| {
        m.text
            .contains("tietie-bot 正在接收更新：\n\nfeat: rust rewrite\n\n⏳ 正在等待 GitHub Actions 启动构建...")
    }));
    let edits = mock_mx.edited.lock().await;
    assert!(edits.iter().any(|e| {
        e.text
            .contains("tietie-bot 正在接收更新：\n\nfeat: rust rewrite\n\n🔨 GitHub Actions 构建中：编译 Release 二进制...")
    }));
    assert!(edits.iter().any(|e| {
        e.text.contains("📦 Actions 构建成功，正在下载构建产物...")
    }));
    assert!(edits.iter().all(|e| !e.text.contains("SHA256")));
    assert!(edits.last().is_some_and(|e| {
        e.text
            .contains("tietie-bot 正在接收更新：\n\nfeat: rust rewrite\n\n✅ 产物已就绪，正在重启服务...")
    }));
    assert_eq!(
        parse_github_repo_slug("git@github.com:rikumi/tietie-bot.git").as_deref(),
        Some("rikumi/tietie-bot")
    );

    gh_srv.abort();
    wh_srv.abort();
    tg_srv.abort();
    Ok(())
}

#[tokio::test]
async fn update_pipeline_stops_without_restart_on_pull_or_build_failure() -> Result<()> {
    let dir = tempdir()?;
    let db = Database::open(dir.path().join("upd.db"))?;
    db.init_all().await?;
    db.set_update_receiver_enabled("mockA", "c1", true).await?;
    db.register_bridge("mockA", "c1", "mockB", "c2").await?;

    let log_msgs = Arc::new(Mutex::new(Vec::<String>::new()));
    let log_msgs_c = Arc::clone(&log_msgs);
    let mock_tg = axum::Router::new().route(
        "/botlogtok/sendMessage",
        axum::routing::post(move |axum::Json(payload): axum::Json<Value>| {
            let l = Arc::clone(&log_msgs_c);
            async move {
                if let Some(t) = payload.get("text").and_then(|v| v.as_str()) {
                    l.lock().await.push(t.to_string());
                }
                axum::Json(json!({ "ok": true, "result": { "message_id": 1 } }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let log_srv = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_tg).await;
    });
    let sink = LogSink::new(LogSinkOptions {
        token: "logtok".to_string(),
        chat_id: "99".to_string(),
        forward_all: false,
        secrets: Vec::new(),
        flush_interval: Duration::from_secs(60),
        api_root: format!("http://127.0.0.1:{port}"),
    });

    let clients = ClientSet::new(db, Some(sink.clone()));
    let a = MockClient::new("mockA");
    let b = MockClient::new("mockB");
    clients.register_client(a.clone()).await;
    clients.register_client(b.clone()).await;

    let valid_bin = b"\x7fELF-valid-bin".to_vec();
    let valid_sha = {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(&valid_bin);
        hex::encode(h.finalize())
    };
    let valid_bin_c = valid_bin.clone();
    let valid_sha_c = valid_sha.clone();
    let valid_bin_rl = valid_bin.clone();
    let valid_sha_rl = valid_sha.clone();
    let rl_meta_polls = Arc::new(Mutex::new(0u32));
    let rl_meta_polls_c = Arc::clone(&rl_meta_polls);

    let mock_gh = axum::Router::new()
        .route(
            "/repos/rikumi/tietie-bot/actions/workflows/build.yml/runs",
            axum::routing::get(|axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>| async move {
                let sha = q.get("head_sha").map(String::as_str).unwrap_or("");
                if sha == "sha-ratelimit" {
                    return (
                        StatusCode::FORBIDDEN,
                        axum::Json(json!({ "message": "API rate limit exceeded for 1.2.3.4" })),
                    );
                }
                let run = if sha == "sha-fail" {
                    json!({ "id": 201, "status": "completed", "conclusion": "failure", "html_url": "https://github.com/rikumi/tietie-bot/actions/runs/201" })
                } else {
                    json!({ "id": 202, "status": "completed", "conclusion": "success", "html_url": "https://github.com/rikumi/tietie-bot/actions/runs/202" })
                };
                (StatusCode::OK, axum::Json(json!({ "workflow_runs": [run] })))
            }),
        )
        .route(
            "/repos/rikumi/tietie-bot/actions/runs/201/jobs",
            axum::routing::get(|| async {
                axum::Json(json!({
                    "jobs": [{
                        "steps": [{ "name": "Run clippy and tests", "status": "completed", "conclusion": "failure" }]
                    }]
                }))
            }),
        )
        .route(
            "/rikumi/tietie-bot/releases/download/ci-bad-sha/metadata.json",
            axum::routing::get(|| async {
                axum::Json(json!({
                    "commit_sha": "sha-bad-hash",
                    "asset_name": "tietie-bot-linux-x86_64",
                    "binary_sha256": "0000000000000000000000000000000000000000000000000000000000000000"
                }))
            }),
        )
        .route(
            "/rikumi/tietie-bot/releases/download/ci-bad-sha/tietie-bot-linux-x86_64",
            axum::routing::get(|| async { b"\x7fELF-tampered".to_vec() }),
        )
        .route(
            "/rikumi/tietie-bot/releases/download/ci-pull-err/metadata.json",
            axum::routing::get(move || {
                let s = valid_sha_c.clone();
                async move {
                    axum::Json(json!({
                        "commit_sha": "sha-pull-err",
                        "asset_name": "tietie-bot-linux-x86_64",
                        "binary_sha256": s
                    }))
                }
            }),
        )
        .route(
            "/rikumi/tietie-bot/releases/download/ci-pull-err/tietie-bot-linux-x86_64",
            axum::routing::get(move || {
                let b = valid_bin_c.clone();
                async move { b }
            }),
        )
        .route(
            "/rikumi/tietie-bot/releases/download/ci-rl/metadata.json",
            axum::routing::get(move || {
                let s = valid_sha_rl.clone();
                let pc = Arc::clone(&rl_meta_polls_c);
                async move {
                    let mut n = pc.lock().await;
                    *n += 1;
                    let sha = if *n == 1 { "old-sha" } else { "sha-ratelimit" };
                    axum::Json(json!({
                        "commit_sha": sha,
                        "asset_name": "tietie-bot-linux-x86_64",
                        "binary_sha256": s
                    }))
                }
            }),
        )
        .route(
            "/rikumi/tietie-bot/releases/download/ci-rl/tietie-bot-linux-x86_64",
            axum::routing::get(move || {
                let b = valid_bin_rl.clone();
                async move { b }
            }),
        );
    let gh_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let gh_port = gh_listener.local_addr()?.port();
    let gh_srv = tokio::spawn(async move {
        let _ = axum::serve(gh_listener, mock_gh).await;
    });

    let target_bin = dir.path().join("tietie-bot");
    std::fs::write(&target_bin, b"\x7fELF-original")?;
    let restarted = Arc::new(AtomicBool::new(false));
    let base_opts = |pull_cmd: Vec<String>| {
        let r = Arc::clone(&restarted);
        UpdateOptions {
            repo_dir: dir.path().to_path_buf(),
            target_binary: target_bin.clone(),
            github_api_base: format!("http://127.0.0.1:{gh_port}"),
            github_release_base: format!("http://127.0.0.1:{gh_port}"),
            workflow_file: "build.yml".to_string(),
            github_token: None,
            pull_cmd,
            poll_interval: Duration::from_millis(10),
            actions_timeout: Duration::from_secs(5),
            edit_throttle: Duration::from_millis(0),
            restart_delay: Duration::from_millis(0),
            verify_elf_magic: true,
            restart_hook: Some(Arc::new(move || r.store(true, Ordering::SeqCst))),
            enforce_singleton: false,
        }
    };

    // Case 1: Actions failed -> logs failed step & URL, edits both bridged chats, NEVER restarts
    let o1 = run_update_pipeline(
        clients.clone(),
        "tietie-bot 正在接收更新：".to_string(),
        Some("fix: test1".to_string()),
        UpdateTarget {
            repo_full_name: "rikumi/tietie-bot".to_string(),
            branch: "main".to_string(),
            head_sha: "sha-fail".to_string(),
        },
        base_opts(vec!["true".to_string()]),
    )
    .await;
    assert_eq!(o1, UpdateOutcome::ActionsFailed);
    assert!(!restarted.load(Ordering::SeqCst));
    assert_eq!(std::fs::read(&target_bin)?, b"\x7fELF-original");
    assert!(a.edited.lock().await.last().unwrap().text.contains("构建失败"));
    assert!(b.edited.lock().await.last().unwrap().text.contains("构建失败"));

    // Case 2: Artifact SHA256 mismatch -> logs error, removes tmp, NEVER replaces or restarts
    let o2 = run_update_pipeline(
        clients.clone(),
        "tietie-bot 正在接收更新：".to_string(),
        Some("fix: test2".to_string()),
        UpdateTarget {
            repo_full_name: "rikumi/tietie-bot".to_string(),
            branch: "bad_sha".to_string(),
            head_sha: "sha-bad-hash".to_string(),
        },
        base_opts(vec!["true".to_string()]),
    )
    .await;
    assert_eq!(o2, UpdateOutcome::ArtifactFailed);
    assert!(!restarted.load(Ordering::SeqCst));
    assert_eq!(std::fs::read(&target_bin)?, b"\x7fELF-original");
    assert!(!target_bin.with_extension("new").exists());

    // Case 3: git pull fails after download -> logs error, cleans tmp, NEVER replaces or restarts
    let o3 = run_update_pipeline(
        clients.clone(),
        "tietie-bot 正在接收更新：".to_string(),
        Some("fix: test3".to_string()),
        UpdateTarget {
            repo_full_name: "rikumi/tietie-bot".to_string(),
            branch: "pull/err".to_string(),
            head_sha: "sha-pull-err".to_string(),
        },
        base_opts(vec![
            "sh".to_string(),
            "-c".to_string(),
            "echo 'merge conflict' >&2; exit 1".to_string(),
        ]),
    )
    .await;
    assert_eq!(o3, UpdateOutcome::PullFailed);
    assert!(!restarted.load(Ordering::SeqCst));
    assert_eq!(std::fs::read(&target_bin)?, b"\x7fELF-original");
    assert!(!target_bin.with_extension("new").exists());

    // Case 4: GitHub API returns 403 rate limit -> transparently falls back to release metadata polling & succeeds
    // Also verifies binary-only deployment (no .git directory, empty pull_cmd) defaults to branch "main".
    assert!(!has_git_repo(dir.path()));
    assert_eq!(
        resolve_update_branch(dir.path()).await.as_deref(),
        Some("main")
    );
    let o4 = run_update_pipeline(
        clients.clone(),
        "tietie-bot 正在接收更新：".to_string(),
        Some("fix: ratelimit fallback".to_string()),
        UpdateTarget {
            repo_full_name: "rikumi/tietie-bot".to_string(),
            branch: "rl".to_string(),
            head_sha: "sha-ratelimit".to_string(),
        },
        base_opts(Vec::new()),
    )
    .await;
    assert_eq!(o4, UpdateOutcome::Succeeded);
    assert!(restarted.load(Ordering::SeqCst));
    assert_eq!(std::fs::read(&target_bin)?, valid_bin);

    sink.flush().await;
    let joined_logs = log_msgs.lock().await.join("\n");
    assert!(joined_logs.contains("Run clippy and tests"));
    assert!(joined_logs.contains("SHA256 校验失败"));
    assert!(joined_logs.contains("merge conflict"));

    gh_srv.abort();
    log_srv.abort();
    Ok(())
}

#[tokio::test]
async fn discord_bot_shared_webhook_prevents_self_echo_and_edits_service_msg() -> Result<()> {
    let dir = tempdir()?;
    let db = Database::open(dir.path().join("dcb-echo.db"))?;
    db.init_all().await?;

    let patched_paths = Arc::new(Mutex::new(Vec::<String>::new()));
    let pp = Arc::clone(&patched_paths);
    let mock_dc = axum::Router::new()
        .route(
            "/channels/{ch}/webhooks",
            axum::routing::get(|| async {
                axum::Json(json!([{
                    "id": "wh-777",
                    "token": "wh-tok",
                    "application_id": "app-123"
                }]))
            }),
        )
        .route(
            "/webhooks/{id}/{tok}",
            axum::routing::post(|| async {
                axum::Json(json!({
                    "id": "msg-wh-1",
                    "channel_id": "ch-1",
                    "content": "hello",
                    "webhook_id": "wh-777",
                    "author": { "id": "wh-777", "username": "Alice", "bot": true }
                }))
            }),
        )
        .route(
            "/channels/{ch}/messages/{mid}",
            axum::routing::patch(
                move |axum::extract::Path((ch, mid)): axum::extract::Path<(String, String)>| {
                    let p = Arc::clone(&pp);
                    async move {
                        p.lock().await.push(format!("channel:{ch}:{mid}"));
                        axum::Json(json!({ "id": mid }))
                    }
                },
            ),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_dc).await;
    });

    let dcb = DiscordBotClient::with_api_base(
        "tok".into(),
        "app-123".into(),
        "贴贴 Bot".into(),
        format!("http://127.0.0.1:{port}"),
        db,
    );

    let sent = dcb
        .send_message(MessageToSend {
            client_name: "discord-bot".to_string(),
            chat_id: "ch-1".to_string(),
            text: "hello".to_string(),
            bridged_message: Some(Box::new(GenericMessage {
                user_display_name: Some("Alice".to_string()),
                ..Default::default()
            })),
            ..Default::default()
        })
        .await?;
    assert_eq!(sent.message_id, "msg-wh-1");

    assert!(
        dcb.should_ignore_incoming_event(&json!({
            "channel_id": "ch-1",
            "webhook_id": "wh-777",
            "author": { "id": "wh-777", "username": "Alice", "bot": true },
            "content": "hello"
        }))
        .await
    );
    assert!(
        !dcb.should_ignore_incoming_event(&json!({
            "channel_id": "ch-1",
            "author": { "id": "user-999", "username": "Bob" },
            "content": "hi"
        }))
        .await
    );

    dcb.edit_message(MessageToEdit {
        client_name: "discord-bot".to_string(),
        chat_id: "ch-1".to_string(),
        message_id: "bot-status-1".to_string(),
        text: "编译完成".to_string(),
        is_service_message: true,
        ..Default::default()
    })
    .await?;
    assert_eq!(
        patched_paths.lock().await.as_slice(),
        &["channel:ch-1:bot-status-1".to_string()]
    );

    srv.abort();
    Ok(())
}

#[tokio::test]
async fn matrix_federation_end_to_end_protocol_and_puppet_flow() -> Result<()> {
    use std::sync::atomic::AtomicBool;
    use tietie_bot::config::MatrixFederationConfig;
    use tietie_bot::clients::matrix::federation::signing::{now_millis, pct_encode, SigningKeyManager};
    use tietie_bot::db::matrix_federation::FederationStore;
    use tietie_bot::clients::matrix::federation::{MatrixFederationServer, PuppetProfileInput};

    let dir = tempdir()?;
    let http = reqwest::Client::new();

    // 1. Initialize our MatrixFederationServer ("puppets.local")
    let db = Database::open(dir.path().join("fed_local.db"))?;
    db.init_all().await?;
    let fed_cfg = MatrixFederationConfig {
        server_name: "puppets.local".to_string(),
        delegate_target: Some("puppets.local:8448".to_string()),
        signing_key_path: dir.path().join("puppets.key").to_string_lossy().to_string(),
        key_version: "k1".to_string(),
        user_prefix: "_tietie_".to_string(),
        ..Default::default()
    };
    let fed = MatrixFederationServer::new(fed_cfg, db.clone(), http.clone()).await?;

    // Verify displayname suffix formatting (defaults to " (Telegram)" for telegram)
    assert_eq!(
        fed.format_puppet_displayname("telegram", "Alice"),
        "Alice (Telegram)"
    );
    assert_eq!(
        fed.format_puppet_displayname("telegram", "Alice (Telegram)"),
        "Alice (Telegram)"
    );
    assert_eq!(
        fed.format_puppet_displayname("discord", "Bob"),
        "Bob (Discord)"
    );

    // Verify auto-derived federation config from AppConfig (only user-visible puppetDisplaynameSuffix in config.json)
    let parsed_app: AppConfig = serde_json::from_value(json!({
        "server": { "host": "https://bot.example.com" },
        "matrix": {
            "username": "bot",
            "server": "matrix.org",
            "token": "tok",
            "puppetDisplaynameSuffix": " [TG]"
        }
    }))?;
    let derived = MatrixFederationConfig::from_app_config(&parsed_app, dir.path());
    assert_eq!(derived.server_name, "bot.example.com");
    assert_eq!(derived.delegate_target.as_deref(), Some("bot.example.com:443"));
    assert_eq!(derived.displayname_suffix, " [TG]");
    assert_eq!(derived.user_prefix, "_tietie_");
    assert_eq!(derived.key_version, "a_tietie");

    let default_app: AppConfig = serde_json::from_value(json!({
        "server": { "host": "bot.example.com" },
        "matrix": { "username": "bot" }
    }))?;
    let derived_default = MatrixFederationConfig::from_app_config(&default_app, dir.path());
    assert_eq!(derived_default.displayname_suffix, " ({platform})");

    // Mount our Axum router on an ephemeral local port
    let local_router = build_router(ServerState {
        config: Arc::new(AppConfig::default()),
        db: db.clone(),
        telegram: None,
        matrix: None,
        matrix_federation: Some(Arc::clone(&fed)),
        clients: None,
        log_sink: None,
        xchat_cache_dir: dir.path().join("xmedia"),
        http: http.clone(),
        update_options: None,
    });
    let local_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let local_port = local_listener.local_addr()?.port();
    let local_base = format!("http://127.0.0.1:{local_port}");
    let local_srv = tokio::spawn(async move {
        let _ = axum::serve(local_listener, local_router).await;
    });

    // 2. Build a simulated remote Matrix homeserver ("remote.local")
    let remote_db = Database::open(dir.path().join("fed_remote.db"))?;
    remote_db.init_all().await?;
    let remote_store = FederationStore::new(remote_db);
    remote_store.init().await?;
    let remote_keys = SigningKeyManager::load_or_generate(
        "remote.local".to_string(),
        &dir.path().join("remote.key"),
        "r1".to_string(),
        remote_store,
        http.clone(),
        vec![],
    )?;
    remote_keys
        .set_endpoint_override("puppets.local", &local_base)
        .await;

    let room_id = "!room1:remote.local";
    let creator = "@admin:remote.local";

    // Create signed room v10 genesis events on remote.local
    let mut create_ev = json!({
        "room_id": room_id,
        "sender": creator,
        "origin": "remote.local",
        "origin_server_ts": now_millis() - 5000,
        "type": "m.room.create",
        "state_key": "",
        "content": { "creator": creator, "room_version": "10" },
        "prev_events": [],
        "auth_events": [],
        "depth": 1
    });
    let create_id = remote_keys.hash_and_sign_pdu(&mut create_ev, "10")?;

    let mut admin_join_ev = json!({
        "room_id": room_id,
        "sender": creator,
        "origin": "remote.local",
        "origin_server_ts": now_millis() - 4000,
        "type": "m.room.member",
        "state_key": creator,
        "content": { "membership": "join" },
        "prev_events": [create_id],
        "auth_events": [create_id],
        "depth": 2
    });
    let admin_join_id = remote_keys.hash_and_sign_pdu(&mut admin_join_ev, "10")?;

    let mut pl_ev = json!({
        "room_id": room_id,
        "sender": creator,
        "origin": "remote.local",
        "origin_server_ts": now_millis() - 3000,
        "type": "m.room.power_levels",
        "state_key": "",
        "content": {
            "users": { creator: 100 },
            "users_default": 0,
            "events_default": 0,
            "state_default": 50
        },
        "prev_events": [admin_join_id],
        "auth_events": [create_id, admin_join_id],
        "depth": 3
    });
    let pl_id = remote_keys.hash_and_sign_pdu(&mut pl_ev, "10")?;

    let mut jr_ev = json!({
        "room_id": room_id,
        "sender": creator,
        "origin": "remote.local",
        "origin_server_ts": now_millis() - 2000,
        "type": "m.room.join_rules",
        "state_key": "",
        "content": { "join_rule": "invite" },
        "prev_events": [pl_id],
        "auth_events": [create_id, admin_join_id, pl_id],
        "depth": 4
    });
    let jr_id = remote_keys.hash_and_sign_pdu(&mut jr_ev, "10")?;

    let invited_flag = Arc::new(AtomicBool::new(false));
    let fail_send_once = Arc::new(AtomicBool::new(false));
    let remote_received_pdus: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));

    let rk_keys = Arc::clone(&remote_keys);
    let rk_send = Arc::clone(&remote_keys);
    let inv_make = Arc::clone(&invited_flag);
    let fail_flag = Arc::clone(&fail_send_once);
    let recv_pdus = Arc::clone(&remote_received_pdus);

    let init_state = Arc::new(vec![
        create_ev.clone(),
        admin_join_ev.clone(),
        pl_ev.clone(),
        jr_ev.clone(),
    ]);
    let init_state_send = Arc::clone(&init_state);
    let create_id_c = create_id.clone();
    let pl_id_c = pl_id.clone();
    let jr_id_c = jr_id.clone();
    let create_id_l = create_id.clone();
    let pl_id_l = pl_id.clone();

    let remote_router = axum::Router::new()
        .route(
            "/_matrix/key/v2/server",
            axum::routing::get({
                let rk = Arc::clone(&rk_keys);
                move || {
                    let rk = Arc::clone(&rk);
                    async move { axum::Json(rk.build_server_keys_response().unwrap()) }
                }
            }),
        )
        .route(
            "/_matrix/federation/v1/make_join/{room_id}/{user_id}",
            axum::routing::get({
                move |axum::extract::Path((rid, uid)): axum::extract::Path<(String, String)>| {
                    let inv = Arc::clone(&inv_make);
                    let cid = create_id_c.clone();
                    let pid = pl_id_c.clone();
                    let jid = jr_id_c.clone();
                    async move {
                        if !inv.load(Ordering::SeqCst) {
                            return (
                                StatusCode::FORBIDDEN,
                                axum::Json(json!({ "errcode": "M_FORBIDDEN", "error": "You are not invited" })),
                            );
                        }
                        (
                            StatusCode::OK,
                            axum::Json(json!({
                                "room_version": "10",
                                "event": {
                                    "room_id": rid,
                                    "sender": uid,
                                    "type": "m.room.member",
                                    "state_key": uid,
                                    "content": { "membership": "join" },
                                    "prev_events": [jid],
                                    "auth_events": [cid, pid, jid],
                                    "depth": 5
                                }
                            })),
                        )
                    }
                }
            }),
        )
        .route(
            "/_matrix/federation/v2/send_join/{room_id}/{event_id}",
            axum::routing::put({
                move |axum::Json(ev): axum::Json<Value>| {
                    let st = Arc::clone(&init_state_send);
                    async move {
                        axum::Json(json!({
                            "origin": "remote.local",
                            "state": *st,
                            "auth_chain": *st,
                            "event": ev
                        }))
                    }
                }
            }),
        )
        .route(
            "/_matrix/federation/v1/make_leave/{room_id}/{user_id}",
            axum::routing::get({
                move |axum::extract::Path((rid, uid)): axum::extract::Path<(String, String)>| {
                    let cid = create_id_l.clone();
                    let pid = pl_id_l.clone();
                    async move {
                        axum::Json(json!({
                            "room_version": "10",
                            "event": {
                                "room_id": rid,
                                "sender": uid,
                                "type": "m.room.member",
                                "state_key": uid,
                                "content": { "membership": "leave" },
                                "prev_events": [],
                                "auth_events": [cid, pid],
                                "depth": 20
                            }
                        }))
                    }
                }
            }),
        )
        .route(
            "/_matrix/federation/v2/send_leave/{room_id}/{event_id}",
            axum::routing::put(|| async { axum::Json(json!({})) }),
        )
        .route(
            "/_matrix/federation/v1/send/{txn_id}",
            axum::routing::put({
                move |axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
                      headers: axum::http::HeaderMap,
                      axum::Json(body): axum::Json<Value>| {
                    let rk = Arc::clone(&rk_send);
                    let ff = Arc::clone(&fail_flag);
                    let rp = Arc::clone(&recv_pdus);
                    async move {
                        if ff.swap(false, Ordering::SeqCst) {
                            return (
                                StatusCode::SERVICE_UNAVAILABLE,
                                axum::Json(json!({ "errcode": "M_UNKNOWN", "error": "temporary outage" })),
                            );
                        }
                        let auth = headers
                            .get(axum::http::header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        let pq = uri.path_and_query().map(|p| p.as_str()).unwrap_or(uri.path());
                        if let Err(e) = rk.verify_x_matrix_request(auth, "PUT", pq, Some(&body)).await {
                            return (
                                StatusCode::UNAUTHORIZED,
                                axum::Json(json!({ "errcode": "M_UNAUTHORIZED", "error": e.to_string() })),
                            );
                        }
                        if let Some(pdus) = body.get("pdus").and_then(|v| v.as_array()) {
                            for p in pdus {
                                rk.verify_remote_pdu(p, "10").await.expect("remote must verify puppet PDU");
                                rp.lock().await.push(p.clone());
                            }
                        }
                        (StatusCode::OK, axum::Json(json!({ "pdus": {} })))
                    }
                }
            }),
        );

    let remote_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let remote_port = remote_listener.local_addr()?.port();
    let remote_base = format!("http://127.0.0.1:{remote_port}");
    let remote_srv = tokio::spawn(async move {
        let _ = axum::serve(remote_listener, remote_router).await;
    });
    fed.keys
        .set_endpoint_override("remote.local", &remote_base)
        .await;

    // 3. Test .well-known, /_matrix/key/v2/server, /version, and X-Matrix auth enforcement
    let wk: Value = http
        .get(format!("{local_base}/.well-known/matrix/server"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(wk["m.server"], "puppets.local:8448");

    let ver: Value = http
        .get(format!("{local_base}/_matrix/federation/v1/version"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(ver["server"]["name"], "tietie-bot-matrix-federation");

    // Unsigned request to protected endpoint must return 401
    let unauth = http
        .post(format!("{local_base}/_matrix/federation/v1/user/keys/query"))
        .json(&json!({ "device_keys": { "@_tietie_telegram_42:puppets.local": [] } }))
        .send()
        .await?;
    assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Signed user/keys/query from remote.local succeeds
    let uk_body = json!({ "device_keys": { "@_tietie_telegram_42:puppets.local": [] } });
    let uk_uri = "/_matrix/federation/v1/user/keys/query";
    let uk_auth = remote_keys.sign_x_matrix_header("POST", uk_uri, "puppets.local", Some(&uk_body))?;
    let uk_resp: Value = http
        .post(format!("{local_base}{uk_uri}"))
        .header(reqwest::header::AUTHORIZATION, uk_auth)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(tietie_bot::clients::matrix::federation::signing::canonical_json_bytes(&uk_body)?)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(
        uk_resp["device_keys"]["@_tietie_telegram_42:puppets.local"],
        json!({})
    );

    // 4. Puppet join (invite-only room triggers invite_cb -> retry make_join -> send_join) + send/edit/react/redact
    let avatar_data_url = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    let puppet_in = PuppetProfileInput {
        source_client: "telegram".to_string(),
        source_user_id: "42".to_string(),
        displayname: "Alice".to_string(),
        avatar_url: Some(avatar_data_url.to_string()),
    };
    let inv_cb_flag = Arc::clone(&invited_flag);
    let invite_cb: tietie_bot::clients::matrix::federation::InviteCallback<'static> = Box::new(move |_rid, _uid| {
        let f = Arc::clone(&inv_cb_flag);
        Box::pin(async move {
            f.store(true, Ordering::SeqCst);
            Ok(())
        })
    });
    let (msg_event_id, puppet_mxid) = fed
        .send_puppet_message(
            room_id,
            &puppet_in,
            json!({ "msgtype": "m.text", "body": "hello from puppet" }),
            Some("remote.local"),
            Some(invite_cb),
        )
        .await?;
    assert!(invited_flag.load(Ordering::SeqCst));
    assert_eq!(puppet_mxid, "@_tietie_telegram_42:puppets.local");
    assert!(msg_event_id.starts_with('$'));

    // Edit & React
    let edit_id = fed
        .edit_puppet_message(
            room_id,
            &puppet_in,
            &msg_event_id,
            json!({ "msgtype": "m.text", "body": "edited from puppet" }),
            Some("remote.local"),
            None,
        )
        .await?;
    let react_id = fed
        .send_puppet_reaction(room_id, &puppet_in, &msg_event_id, "🎉", Some("remote.local"), None)
        .await?;
    assert!(edit_id.starts_with('$'));
    assert!(react_id.starts_with('$'));
    assert_eq!(remote_received_pdus.lock().await.len(), 3);

    // 5. Query profile + Authenticated Federation Media (Matrix v1.11+ multipart/mixed)
    let prof_uri = format!(
        "/_matrix/federation/v1/query/profile?user_id={}",
        pct_encode(&puppet_mxid)
    );
    let prof_auth = remote_keys.sign_x_matrix_header("GET", &prof_uri, "puppets.local", None)?;
    let prof: Value = http
        .get(format!("{local_base}{prof_uri}"))
        .header(reqwest::header::AUTHORIZATION, prof_auth)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(prof["displayname"], "Alice (Telegram)");
    let avatar_mxc = prof["avatar_url"].as_str().expect("avatar_url mxc");
    let media_id = avatar_mxc
        .strip_prefix("mxc://puppets.local/")
        .expect("mxc prefix");

    // Unauthenticated media download must be rejected with 401
    let media_uri = format!("/_matrix/federation/v1/media/download/{media_id}");
    let unauth_media = http.get(format!("{local_base}{media_uri}")).send().await?;
    assert_eq!(unauth_media.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Authenticated media download returns multipart/mixed with image/png payload
    let media_auth = remote_keys.sign_x_matrix_header("GET", &media_uri, "puppets.local", None)?;
    let media_resp = http
        .get(format!("{local_base}{media_uri}"))
        .header(reqwest::header::AUTHORIZATION, media_auth)
        .send()
        .await?;
    assert_eq!(media_resp.status(), reqwest::StatusCode::OK);
    let ct = media_resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .unwrap()
        .to_str()?;
    assert!(ct.starts_with("multipart/mixed; boundary="));
    let media_bytes = media_resp.bytes().await?;
    let media_str = String::from_utf8_lossy(&media_bytes);
    assert!(media_str.contains("Content-Type: application/json\r\n\r\n{}"));
    assert!(media_str.contains("Content-Type: image/png"));

    // 6. Test passive backfill & state inspection endpoints
    for uri in [
        format!("/_matrix/federation/v1/event/{}", pct_encode(&msg_event_id)),
        format!(
            "/_matrix/federation/v1/event_auth/{}/{}",
            pct_encode(room_id),
            pct_encode(&msg_event_id)
        ),
        format!("/_matrix/federation/v1/state/{}", pct_encode(room_id)),
        format!("/_matrix/federation/v1/state_ids/{}", pct_encode(room_id)),
        format!(
            "/_matrix/federation/v1/backfill/{}?v={}&limit=5",
            pct_encode(room_id),
            pct_encode(&react_id)
        ),
    ] {
        let auth = remote_keys.sign_x_matrix_header("GET", &uri, "puppets.local", None)?;
        let resp = http
            .get(format!("{local_base}{uri}"))
            .header(reqwest::header::AUTHORIZATION, auth)
            .send()
            .await?;
        assert_eq!(resp.status(), reqwest::StatusCode::OK, "GET {uri} failed");
    }

    let me_uri = format!(
        "/_matrix/federation/v1/get_missing_events/{}",
        pct_encode(room_id)
    );
    let me_body = json!({
        "limit": 10,
        "earliest_events": [msg_event_id],
        "latest_events": [react_id]
    });
    let me_auth = remote_keys.sign_x_matrix_header("POST", &me_uri, "puppets.local", Some(&me_body))?;
    let me_resp: Value = http
        .post(format!("{local_base}{me_uri}"))
        .header(reqwest::header::AUTHORIZATION, me_auth)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(tietie_bot::clients::matrix::federation::signing::canonical_json_bytes(&me_body)?)
        .send()
        .await?
        .json()
        .await?;
    assert!(!me_resp["events"].as_array().unwrap().is_empty());

    // 7. Inbound transaction: State Resolution v2 + Tombstone + Deduplication
    let mut tomb_ev = json!({
        "room_id": room_id,
        "sender": creator,
        "origin": "remote.local",
        "origin_server_ts": now_millis(),
        "type": "m.room.tombstone",
        "state_key": "",
        "content": { "body": "Room upgraded", "replacement_room": "!room2:remote.local" },
        "prev_events": [react_id],
        "auth_events": [create_id, admin_join_id, pl_id],
        "depth": 9
    });
    let _tomb_id = remote_keys.hash_and_sign_pdu(&mut tomb_ev, "10")?;

    let send_uri = "/_matrix/federation/v1/send/remote_txn_1";
    let txn_body = json!({
        "origin": "remote.local",
        "origin_server_ts": now_millis(),
        "pdus": [tomb_ev]
    });
    let send_auth = remote_keys.sign_x_matrix_header("PUT", send_uri, "puppets.local", Some(&txn_body))?;
    let send_res = http
        .put(format!("{local_base}{send_uri}"))
        .header(reqwest::header::AUTHORIZATION, send_auth.clone())
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(tietie_bot::clients::matrix::federation::signing::canonical_json_bytes(&txn_body)?)
        .send()
        .await?;
    assert_eq!(send_res.status(), reqwest::StatusCode::OK);
    let room_meta = fed.store.get_room(room_id).await?.unwrap();
    assert_eq!(
        room_meta.tombstone_replacement.as_deref(),
        Some("!room2:remote.local")
    );

    // Duplicate txn_id is deduplicated cleanly
    let dup_res: Value = http
        .put(format!("{local_base}{send_uri}"))
        .header(reqwest::header::AUTHORIZATION, send_auth)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(tietie_bot::clients::matrix::federation::signing::canonical_json_bytes(&txn_body)?)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(dup_res["pdus"], json!({}));

    // 8. Inbound invite co-signing
    let mut inv_ev = json!({
        "room_id": "!newroom:remote.local",
        "sender": creator,
        "origin": "remote.local",
        "origin_server_ts": now_millis(),
        "type": "m.room.member",
        "state_key": puppet_mxid,
        "content": { "membership": "invite" },
        "prev_events": [],
        "auth_events": [create_id, admin_join_id],
        "depth": 2
    });
    let inv_ev_id = remote_keys.hash_and_sign_pdu(&mut inv_ev, "10")?;
    let inv_uri = format!(
        "/_matrix/federation/v2/invite/{}/{}",
        pct_encode("!newroom:remote.local"),
        pct_encode(&inv_ev_id)
    );
    let inv_body = json!({ "room_version": "10", "event": inv_ev });
    let inv_auth = remote_keys.sign_x_matrix_header("PUT", &inv_uri, "puppets.local", Some(&inv_body))?;
    let inv_resp: Value = http
        .put(format!("{local_base}{inv_uri}"))
        .header(reqwest::header::AUTHORIZATION, inv_auth.clone())
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(tietie_bot::clients::matrix::federation::signing::canonical_json_bytes(&inv_body)?)
        .send()
        .await?
        .json()
        .await?;
    assert!(inv_resp["event"]["signatures"]["puppets.local"].is_object());

    // Simulate nginx `proxy_pass http://localhost:8383/;` decoding %21/%3A/%24 in path
    let decoded_inv_uri = format!("/_matrix/federation/v2/invite/!newroom:remote.local/{inv_ev_id}");
    let inv_resp_decoded: Value = http
        .put(format!("{local_base}{decoded_inv_uri}"))
        .header(reqwest::header::AUTHORIZATION, inv_auth)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(tietie_bot::clients::matrix::federation::signing::canonical_json_bytes(&inv_body)?)
        .send()
        .await?
        .json()
        .await?;
    assert!(inv_resp_decoded["event"]["signatures"]["puppets.local"].is_object());

    // 9. Outbound queue retry on transient remote failure
    fail_send_once.store(true, Ordering::SeqCst);
    let _redact_id = fed
        .redact_puppet_event(room_id, &puppet_mxid, &react_id, Some("cleanup"))
        .await?;
    // Initially failed -> enqueued with 5s delay; mark due now to test immediate worker retry
    fed.store.mark_all_outbound_due_now().await?;
    let delivered = fed.process_outbound_queue_once().await?;
    assert_eq!(delivered, 1);
    assert_eq!(remote_received_pdus.lock().await.len(), 4);

    // 10. Leave room
    let leave_id = fed.leave_room(room_id, &puppet_mxid).await?;
    assert!(leave_id.starts_with('$'));
    let mem = fed.store.get_puppet_membership(&puppet_mxid, room_id).await?.unwrap();
    assert_eq!(mem.membership, "leave");

    local_srv.abort();
    remote_srv.abort();
    Ok(())
}

#[tokio::test]
async fn chat_members_query_and_matrix_puppet_preprovisioning_and_removal() -> Result<()> {
    use tietie_bot::clients::telegram::{
        emit_telegram_chat_member_membership_change, emit_telegram_message_member_changes,
    };
    use tietie_bot::clients::{ChatMembershipAction, GenericChatMember, GenericChatMemberEvent};
    use tietie_bot::config::MatrixFederationConfig;
    use tietie_bot::clients::matrix::federation::signing::{now_millis, SigningKeyManager};
    use tietie_bot::db::matrix_federation::FederationStore;
    use tietie_bot::clients::matrix::federation::MatrixFederationServer;

    let dir = tempdir()?;
    let http = reqwest::Client::new();
    let db = Database::open(dir.path().join("members_sync.db"))?;
    db.init_all().await?;

    // 1. Mock Telegram Bot API (getMe + getChatAdministrators including self bot + sendMessage)
    let tg_router = axum::Router::new()
        .route(
            "/botTEST/getMe",
            axum::routing::post(|| async {
                axum::Json(json!({
                    "ok": true,
                    "result": { "id": 9999, "is_bot": true, "first_name": "TietieBot", "username": "tietie_bot" }
                }))
            }),
        )
        .route(
            "/botTEST/getChatAdministrators",
            axum::routing::post(|| async {
                axum::Json(json!({
                    "ok": true,
                    "result": [
                        {
                            "status": "administrator",
                            "user": { "id": 9999, "is_bot": true, "first_name": "TietieBot", "username": "tietie_bot" }
                        },
                        {
                            "status": "administrator",
                            "user": { "id": 101, "first_name": "Alice", "username": "alice_tg" }
                        }
                    ]
                }))
            }),
        )
        .route(
            "/botTEST/sendMessage",
            axum::routing::post(|| async {
                axum::Json(json!({
                    "ok": true,
                    "result": {
                        "message_id": 777,
                        "date": 1700000000,
                        "chat": { "id": -1001, "type": "supergroup" },
                        "from": { "id": 9999, "is_bot": true, "first_name": "TietieBot" },
                        "text": "tietie-bot 已成功重新启动"
                    }
                }))
            }),
        );
    let tg_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let tg_port = tg_listener.local_addr()?.port();
    let tg_srv = tokio::spawn(async move {
        let _ = axum::serve(tg_listener, tg_router).await;
    });
    let tg = TelegramBotClient::with_api_root(
        "TEST".to_string(),
        format!("http://127.0.0.1:{tg_port}"),
        "https://bot.local".to_string(),
        db.clone(),
    );
    let tg_members = tg.get_chat_members("-1001").await?.unwrap();
    assert_eq!(tg_members.len(), 1);
    assert_eq!(tg_members[0].user_id, "101");
    assert_eq!(tg_members[0].user_display_name.as_deref(), Some("Alice"));

    // Verify Telegram chat_member & message member join/leave event emission
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    emit_telegram_chat_member_membership_change(
        &json!({
            "chat": { "id": -1001 },
            "old_chat_member": { "status": "left", "user": { "id": 202, "first_name": "Bob" } },
            "new_chat_member": { "status": "member", "user": { "id": 202, "first_name": "Bob", "username": "bob_tg" } }
        }),
        "https://bot.local",
        None,
        &ev_tx,
    );
    emit_telegram_message_member_changes(
        &json!({
            "chat": { "id": -1001 },
            "left_chat_member": { "id": 202, "first_name": "Bob" }
        }),
        "https://bot.local",
        None,
        &ev_tx,
    );
    let first_ev = ev_rx.recv().await.unwrap();
    match first_ev {
        ClientEvent::MemberChanged(me) => {
            assert_eq!(me.action, ChatMembershipAction::Join);
            assert_eq!(me.member.user_id, "202");
        }
        other => panic!("expected MemberChanged(Join), got {other:?}"),
    }
    let second_ev = ev_rx.recv().await.unwrap();
    match second_ev {
        ClientEvent::MemberChanged(me) => {
            assert_eq!(me.action, ChatMembershipAction::Leave);
            assert_eq!(me.member.user_id, "202");
        }
        other => panic!("expected MemberChanged(Leave), got {other:?}"),
    }

    // Whitelist filter: membership join/leave and all other Telegram service messages must NEVER be dispatched
    for service_msg in [
        json!({
            "message_id": 901,
            "date": 1700000100,
            "chat": { "id": -1001, "type": "supergroup" },
            "from": { "id": 101, "first_name": "Alice" },
            "new_chat_members": [{ "id": 202, "first_name": "Bob" }]
        }),
        json!({
            "message_id": 902,
            "date": 1700000101,
            "chat": { "id": -1001, "type": "supergroup" },
            "from": { "id": 101, "first_name": "Alice" },
            "left_chat_member": { "id": 202, "first_name": "Bob" }
        }),
        json!({
            "message_id": 903,
            "date": 1700000102,
            "chat": { "id": -1001, "type": "supergroup" },
            "from": { "id": 101, "first_name": "Alice" },
            "new_chat_title": "Renamed Group"
        }),
        json!({
            "message_id": 904,
            "date": 1700000103,
            "chat": { "id": -1001, "type": "supergroup" },
            "from": { "id": 101, "first_name": "Alice" },
            "pinned_message": { "message_id": 1, "text": "old msg" }
        }),
        json!({
            "message_id": 905,
            "date": 1700000104,
            "chat": { "id": -1001, "type": "supergroup" },
            "from": { "id": 101, "first_name": "Alice" },
            "video_chat_started": {}
        }),
        json!({
            "message_id": 906,
            "date": 1700000105,
            "chat": { "id": -1001, "type": "supergroup" },
            "from": { "id": 101, "first_name": "Alice" },
            "forum_topic_created": { "name": "General", "icon_color": 7322096 }
        }),
    ] {
        tg.dispatch_incoming_message(&service_msg, &ev_tx, Duration::from_millis(20))
            .await;
    }
    assert!(
        ev_rx.try_recv().is_err(),
        "Telegram service messages must not emit ClientEvent::Message"
    );

    // 2. Mock Discord Bot REST (channels/{id} + guilds/{gid} + guilds/{gid}/members) with private channel overwrites
    let dc_router = axum::Router::new()
        .route(
            "/channels/ch-9",
            axum::routing::get(|| async {
                axum::Json(json!({
                    "id": "ch-9",
                    "name": "bot-testing",
                    "type": 0,
                    "guild_id": "g-9",
                    "permission_overwrites": [
                        { "id": "g-9", "type": 0, "allow": "0", "deny": "1024" },
                        { "id": "role-vip", "type": 0, "allow": "1024", "deny": "0" },
                        { "id": "dc-allow", "type": 1, "allow": "1024", "deny": "0" },
                        { "id": "dc-deny", "type": 1, "allow": "0", "deny": "1024" }
                    ]
                }))
            }),
        )
        .route(
            "/guilds/g-9",
            axum::routing::get(|| async {
                axum::Json(json!({
                    "id": "g-9",
                    "name": "TestGuild",
                    "owner_id": "dc-owner",
                    "roles": [
                        { "id": "g-9", "permissions": "1024" },
                        { "id": "role-admin", "permissions": "8" },
                        { "id": "role-vip", "permissions": "0" }
                    ]
                }))
            }),
        )
        .route(
            "/guilds/g-9/members",
            axum::routing::get(|| async {
                axum::Json(json!([
                    {
                        "nick": "CarolNick",
                        "roles": ["role-vip"],
                        "user": { "id": "dc-303", "username": "carol", "avatar": "abc123" }
                    },
                    {
                        "roles": [],
                        "user": { "id": "dc-owner", "username": "owner" }
                    },
                    {
                        "roles": ["role-admin"],
                        "user": { "id": "dc-admin", "username": "admin" }
                    },
                    {
                        "roles": [],
                        "user": { "id": "dc-allow", "username": "explicit_allow" }
                    },
                    {
                        "roles": [],
                        "user": { "id": "dc-noperm", "username": "outsider" }
                    },
                    {
                        "roles": ["role-vip"],
                        "user": { "id": "dc-deny", "username": "explicit_deny" }
                    }
                ]))
            }),
        );
    let dc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let dc_port = dc_listener.local_addr()?.port();
    let dc_srv = tokio::spawn(async move {
        let _ = axum::serve(dc_listener, dc_router).await;
    });
    let dcb = DiscordBotClient::with_api_base(
        "dc-tok".to_string(),
        "cid".to_string(),
        "贴贴 Bot".to_string(),
        format!("http://127.0.0.1:{dc_port}"),
        db.clone(),
    );
    let dc_members = dcb.get_chat_members("ch-9").await?.unwrap();
    let dc_ids: Vec<&str> = dc_members.iter().map(|m| m.user_id.as_str()).collect();
    assert_eq!(dc_ids, vec!["dc-303", "dc-owner", "dc-admin", "dc-allow"]);
    assert_eq!(dc_members[0].user_display_name.as_deref(), Some("CarolNick"));
    assert_eq!(
        dc_members[0].user_avatar_url.as_deref(),
        Some("https://cdn.discordapp.com/avatars/dc-303/abc123.png")
    );

    // 3. Matrix federation server + remote mock HS (CS + Federation APIs)
    let fed_cfg = MatrixFederationConfig {
        server_name: "puppets.local".to_string(),
        signing_key_path: dir.path().join("p2.key").to_string_lossy().to_string(),
        ..Default::default()
    };
    let fed = MatrixFederationServer::new(fed_cfg, db.clone(), http.clone()).await?;

    let remote_db = Database::open(dir.path().join("rem2.db"))?;
    remote_db.init_all().await?;
    let remote_store = FederationStore::new(remote_db);
    remote_store.init().await?;
    let remote_keys = SigningKeyManager::load_or_generate(
        "remote.local".to_string(),
        &dir.path().join("r2.key"),
        "r2".to_string(),
        remote_store,
        http.clone(),
        vec![],
    )?;

    let room_id = "!syncroom:remote.local";
    let creator = "@admin:remote.local";
    let mut create_ev = json!({
        "room_id": room_id, "sender": creator, "origin": "remote.local",
        "origin_server_ts": now_millis() - 5000, "type": "m.room.create", "state_key": "",
        "content": { "creator": creator, "room_version": "10" },
        "prev_events": [], "auth_events": [], "depth": 1
    });
    let create_id = remote_keys.hash_and_sign_pdu(&mut create_ev, "10")?;
    let mut pl_ev = json!({
        "room_id": room_id, "sender": creator, "origin": "remote.local",
        "origin_server_ts": now_millis() - 4000, "type": "m.room.power_levels", "state_key": "",
        "content": { "users": { creator: 100 }, "users_default": 0, "events_default": 0, "state_default": 50 },
        "prev_events": [create_id], "auth_events": [create_id], "depth": 2
    });
    let pl_id = remote_keys.hash_and_sign_pdu(&mut pl_ev, "10")?;
    let init_state = Arc::new(vec![create_ev, pl_ev]);

    let joined_puppets: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let left_puppets: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let real_bot_sent: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let invite_429_once = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let dc_429_once = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let jp_c = Arc::clone(&joined_puppets);
    let lp_c = Arc::clone(&left_puppets);
    let rbs_c = Arc::clone(&real_bot_sent);
    let inv_429_c = Arc::clone(&invite_429_once);
    let dc_429_c = Arc::clone(&dc_429_once);
    let st_c = Arc::clone(&init_state);
    let cid_j = create_id.clone();
    let pid_j = pl_id.clone();
    let cid_l = create_id.clone();
    let pid_l = pl_id.clone();

    let mx_remote_router = axum::Router::new()
        .route(
            "/_matrix/client/v3/rooms/{room_id}/invite",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                let flag = Arc::clone(&inv_429_c);
                let dc_flag = Arc::clone(&dc_429_c);
                async move {
                    let uid = body.get("user_id").and_then(|v| v.as_str()).unwrap_or("");
                    if uid.contains("discord-bot_dc-303") && dc_flag.swap(false, Ordering::SeqCst) {
                        return (
                            StatusCode::TOO_MANY_REQUESTS,
                            axum::Json(json!({
                                "errcode": "M_LIMIT_EXCEEDED",
                                "error": "Too Many Requests",
                                "retry_after_ms": 120
                            })),
                        );
                    }
                    if uid.contains("telegram_101") && flag.swap(false, Ordering::SeqCst) {
                        return (
                            StatusCode::TOO_MANY_REQUESTS,
                            axum::Json(json!({
                                "errcode": "M_LIMIT_EXCEEDED",
                                "error": "Too Many Requests",
                                "retry_after_ms": 50
                            })),
                        );
                    }
                    (StatusCode::OK, axum::Json(json!({})))
                }
            }),
        )
        .route(
            "/_matrix/client/v3/rooms/{room_id}/send/m.room.message/{txn_id}",
            axum::routing::put(move |axum::Json(body): axum::Json<Value>| {
                let rbs = Arc::clone(&rbs_c);
                async move {
                    if let Some(b) = body.get("body").and_then(|v| v.as_str()) {
                        rbs.lock().await.push(b.to_string());
                    }
                    axum::Json(json!({ "event_id": "$realbot1" }))
                }
            }),
        )
        .route(
            "/_matrix/client/v3/rooms/{room_id}/joined_members",
            axum::routing::get(|| async {
                axum::Json(json!({
                    "joined": {
                        "@realuser:remote.local": { "display_name": "Real Matrix User" },
                        "@_tietie_telegram_101:puppets.local": { "display_name": "Alice (Telegram)" }
                    }
                }))
            }),
        )
        .route(
            "/_matrix/federation/v1/make_join/{room_id}/{user_id}",
            axum::routing::get({
                let dc_429_m = Arc::clone(&dc_429_once);
                move |axum::extract::Path((rid, uid)): axum::extract::Path<(String, String)>| {
                    let cid = cid_j.clone();
                    let pid = pid_j.clone();
                    let dc_m = Arc::clone(&dc_429_m);
                    async move {
                        if uid.contains("discord-bot_dc-303") && dc_m.load(Ordering::SeqCst) {
                            return (
                                StatusCode::FORBIDDEN,
                                axum::Json(json!({ "errcode": "M_FORBIDDEN", "error": "You are not invited" })),
                            );
                        }
                        (
                            StatusCode::OK,
                            axum::Json(json!({
                                "room_version": "10",
                                "event": {
                                    "room_id": rid, "sender": uid, "type": "m.room.member", "state_key": uid,
                                    "content": { "membership": "join" },
                                    "prev_events": [pid], "auth_events": [cid, pid], "depth": 3
                                }
                            })),
                        )
                    }
                }
            }),
        )
        .route(
            "/_matrix/federation/v2/send_join/{room_id}/{event_id}",
            axum::routing::put(move |axum::Json(ev): axum::Json<Value>| {
                let jp = Arc::clone(&jp_c);
                let st = Arc::clone(&st_c);
                async move {
                    if let Some(u) = ev.get("state_key").and_then(|v| v.as_str()) {
                        jp.lock().await.push(u.to_string());
                    }
                    axum::Json(json!({
                        "origin": "remote.local",
                        "state": *st,
                        "auth_chain": *st,
                        "event": ev
                    }))
                }
            }),
        )
        .route(
            "/_matrix/federation/v1/make_leave/{room_id}/{user_id}",
            axum::routing::get(move |axum::extract::Path((rid, uid)): axum::extract::Path<(String, String)>| {
                let cid = cid_l.clone();
                let pid = pid_l.clone();
                async move {
                    axum::Json(json!({
                        "room_version": "10",
                        "event": {
                            "room_id": rid, "sender": uid, "type": "m.room.member", "state_key": uid,
                            "content": { "membership": "leave" },
                            "prev_events": [pid], "auth_events": [cid, pid], "depth": 10
                        }
                    }))
                }
            }),
        )
        .route(
            "/_matrix/federation/v2/send_leave/{room_id}/{event_id}",
            axum::routing::put(move |axum::Json(ev): axum::Json<Value>| {
                let lp = Arc::clone(&lp_c);
                async move {
                    if let Some(u) = ev.get("state_key").and_then(|v| v.as_str()) {
                        lp.lock().await.push(u.to_string());
                    }
                    axum::Json(json!({}))
                }
            }),
        );
    let mx_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let mx_port = mx_listener.local_addr()?.port();
    let mx_base = format!("http://127.0.0.1:{mx_port}");
    let mx_srv = tokio::spawn(async move {
        let _ = axum::serve(mx_listener, mx_remote_router).await;
    });

    fed.keys
        .set_endpoint_override("remote.local", &mx_base)
        .await;
    let mx = MatrixUserBotClient::new(
        mx_base.clone(),
        "mx-tok".to_string(),
        "https://bot.local".to_string(),
        dir.path().join("mx_state.json"),
    );
    mx.set_federation(Arc::clone(&fed)).await;

    // Matrix get_chat_members excludes local puppets
    let mx_members = mx.get_chat_members(room_id).await?.unwrap();
    assert_eq!(mx_members.len(), 1);
    assert_eq!(mx_members[0].user_id, "@realuser:remote.local");

    // invite_user automatically retries on 429 M_LIMIT_EXCEEDED
    mx.invite_user(room_id, "@_tietie_telegram_101:puppets.local")
        .await?;
    assert!(!invite_429_once.load(Ordering::SeqCst));

    // Wire ClientSet with bridge between telegram:-1001 and matrix:!syncroom:remote.local
    db.register_bridge("telegram", "-1001", "matrix", room_id)
        .await?;
    let clients = ClientSet::new(db.clone(), None);
    clients.register_client(tg as _).await;
    clients.register_client(Arc::clone(&mx) as _).await;

    // Bot's own service message bridged to Matrix must use the real Matrix bot account, never creating a bot puppet
    clients
        .send_bot_message(MessageToSend {
            client_name: "telegram".to_string(),
            chat_id: "-1001".to_string(),
            text: "tietie-bot 已成功重新启动".to_string(),
            ..Default::default()
        })
        .await?;
    assert_eq!(
        real_bot_sent.lock().await.as_slice(),
        &["tietie-bot 已成功重新启动".to_string()]
    );
    assert!(fed.store.get_puppet_by_source("telegram", "9999").await?.is_none());

    // sync_all_bridged_members queries Telegram members and pre-provisions Alice puppet in Matrix
    clients.sync_all_bridged_members().await;
    mx.flush_puppet_sync_queue().await;
    assert_eq!(
        joined_puppets.lock().await.as_slice(),
        &["@_tietie_telegram_101:puppets.local".to_string()]
    );
    let alice_rec = fed
        .store
        .get_puppet_by_source("telegram", "101")
        .await?
        .unwrap();
    assert_eq!(alice_rec.displayname.as_deref(), Some("Alice (Telegram)"));

    // Test platform-wide 429 deferral to queue tail:
    // Enqueue discord-bot dc-303 (triggers 429) & dc-owner, followed by telegram 202.
    // All discord-bot tasks defer to tail; telegram 202 joins FIRST, then discord-bot retries after cooldown.
    mx.sync_chat_members(
        room_id,
        "discord-bot",
        &[
            GenericChatMember {
                client_name: "discord-bot".to_string(),
                chat_id: "ch-9".to_string(),
                user_id: "dc-303".to_string(),
                user_display_name: Some("Carol".to_string()),
                ..Default::default()
            },
            GenericChatMember {
                client_name: "discord-bot".to_string(),
                chat_id: "ch-9".to_string(),
                user_id: "dc-owner".to_string(),
                user_display_name: Some("Owner".to_string()),
                ..Default::default()
            },
        ],
    )
    .await?;
    clients
        .handle_member_changed(GenericChatMemberEvent {
            member: GenericChatMember {
                client_name: "telegram".to_string(),
                chat_id: "-1001".to_string(),
                user_id: "202".to_string(),
                user_handle: Some("bob_tg".to_string()),
                user_display_name: Some("Bob".to_string()),
                user_avatar_url: None,
            },
            action: ChatMembershipAction::Join,
        })
        .await;
    mx.flush_puppet_sync_queue().await;
    let joined_snapshot = joined_puppets.lock().await.clone();
    assert_eq!(joined_snapshot.len(), 4);
    // Telegram 202 must precede deferred discord-bot members after dc-303 hit 429
    let pos_tg_202 = joined_snapshot
        .iter()
        .position(|u| u == "@_tietie_telegram_202:puppets.local")
        .unwrap();
    let pos_dc_303 = joined_snapshot
        .iter()
        .position(|u| u == "@_tietie_discord-bot_dc-303:puppets.local")
        .unwrap();
    let pos_dc_owner = joined_snapshot
        .iter()
        .position(|u| u == "@_tietie_discord-bot_dc-owner:puppets.local")
        .unwrap();
    assert!(
        pos_tg_202 < pos_dc_303 && pos_tg_202 < pos_dc_owner,
        "expected telegram:202 before deferred discord-bot tasks, got {joined_snapshot:?}"
    );

    // Member Leave event -> removes Bob puppet from Matrix room
    clients
        .handle_member_changed(GenericChatMemberEvent {
            member: GenericChatMember {
                client_name: "telegram".to_string(),
                chat_id: "-1001".to_string(),
                user_id: "202".to_string(),
                user_handle: Some("bob_tg".to_string()),
                user_display_name: Some("Bob".to_string()),
                user_avatar_url: None,
            },
            action: ChatMembershipAction::Leave,
        })
        .await;
    mx.flush_puppet_sync_queue().await;
    assert_eq!(
        left_puppets.lock().await.as_slice(),
        &["@_tietie_telegram_202:puppets.local".to_string()]
    );
    let bob_mem = fed
        .store
        .get_puppet_membership("@_tietie_telegram_202:puppets.local", room_id)
        .await?
        .unwrap();
    assert_eq!(bob_mem.membership, "leave");

    tg_srv.abort();
    dc_srv.abort();
    mx_srv.abort();
    Ok(())
}
#[tokio::test]
async fn puppet_media_omits_placeholder_prefix_while_non_puppet_keeps_it() -> Result<()> {
    use axum::extract::Path as AxumPath;
    use axum::http::StatusCode;
    use axum::routing::{get, post, put};
    use axum::Router;
    use tietie_bot::clients::matrix::federation::signing::{now_millis, SigningKeyManager};
    use tietie_bot::clients::matrix::federation::MatrixFederationServer;
    use tietie_bot::config::MatrixFederationConfig;
    use tietie_bot::db::matrix_federation::FederationStore;

    let dir = tempdir()?;
    let http = reqwest::Client::new();
    let db = Database::open(dir.path().join("db.sqlite"))?;
    db.init_all().await?;

    // --- 1. Mock Telegram API (records sendPhoto payloads) ---
    let tg_sent_photos: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let tg_sent_photos_c = Arc::clone(&tg_sent_photos);
    let tg_app = Router::new()
        .route(
            "/botTEST/sendPhoto",
            post(move |axum::Json(body): axum::Json<Value>| {
                let log = Arc::clone(&tg_sent_photos_c);
                async move {
                    log.lock().await.push(body.clone());
                    axum::Json(json!({
                        "ok": true,
                        "result": {
                            "message_id": 701,
                            "chat": { "id": -2002, "type": "supergroup" },
                            "date": 1700000000,
                            "caption": body.get("caption").and_then(|v| v.as_str()).unwrap_or("")
                        }
                    }))
                }
            }),
        )
        .route(
            "/botTEST/getMe",
            post(|| async {
                axum::Json(json!({ "ok": true, "result": { "id": 9999, "is_bot": true, "first_name": "Bot" } }))
            }),
        );
    let tg_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let tg_port = tg_listener.local_addr()?.port();
    let tg_srv = tokio::spawn(async move {
        let _ = axum::serve(tg_listener, tg_app).await;
    });
    let tg = TelegramBotClient::with_api_root(
        "TEST".into(),
        format!("http://127.0.0.1:{tg_port}"),
        "https://bot.test".into(),
        db.clone(),
    );

    // Verify Telegram transform_message places media placeholder in media_bridging_prefix,
    // and TGS animated sticker (no media) stays in bridging_prefix.
    let tg_photo_only = tg
        .transform_message(&json!({
            "message_id": 10,
            "date": 1700000001,
            "chat": { "id": -1001, "type": "supergroup" },
            "from": { "id": 101, "first_name": "Alice", "username": "alice_tg" },
            "photo": [{ "file_id": "fid-1", "file_unique_id": "uniq-1", "width": 100, "height": 100, "file_size": 1234 }]
        }))
        .await;
    assert_eq!(tg_photo_only.text, "");
    assert_eq!(tg_photo_only.bridging_prefix, None);
    assert_eq!(
        tg_photo_only.media_bridging_prefix.as_deref(),
        Some("[图片] ")
    );
    assert!(tg_photo_only.media.is_some());

    let tg_photo_caption = tg
        .transform_message(&json!({
            "message_id": 11,
            "date": 1700000002,
            "chat": { "id": -1001, "type": "supergroup" },
            "from": { "id": 101, "first_name": "Alice", "username": "alice_tg" },
            "caption": "好看的图",
            "photo": [{ "file_id": "fid-2", "file_unique_id": "uniq-2", "width": 100, "height": 100, "file_size": 1234 }]
        }))
        .await;
    assert_eq!(tg_photo_caption.text, "好看的图");
    assert_eq!(
        tg_photo_caption.media_bridging_prefix.as_deref(),
        Some("[图片] ")
    );

    let tg_tgs_sticker = tg
        .transform_message(&json!({
            "message_id": 12,
            "date": 1700000003,
            "chat": { "id": -1001, "type": "supergroup" },
            "from": { "id": 101, "first_name": "Alice", "username": "alice_tg" },
            "sticker": { "file_id": "fid-tgs", "file_unique_id": "uniq-tgs", "emoji": "😀", "is_animated": true }
        }))
        .await;
    assert!(tg_tgs_sticker.media.is_none());
    assert_eq!(tg_tgs_sticker.media_bridging_prefix, None);
    assert_eq!(
        tg_tgs_sticker.bridging_prefix.as_deref(),
        Some("[😀 TGS 贴纸] https://bot.test/tgsuniq/uniq-tgs ")
    );

    // --- 2. Mock Discord Bot API (one webhook channel + one non-webhook fallback channel) ---
    let dc_webhook_posts: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let dc_channel_posts: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let dc_wh_c = Arc::clone(&dc_webhook_posts);
    let dc_ch_c = Arc::clone(&dc_channel_posts);
    let dc_app = Router::new()
        .route(
            "/channels/{ch}/webhooks",
            get(|AxumPath(ch): AxumPath<String>| async move {
                if ch == "ch-wh" {
                    (
                        StatusCode::OK,
                        axum::Json(json!([{ "id": "wh-1", "token": "tok-1", "name": "贴贴 Bot", "application_id": "app-1" }])),
                    )
                } else {
                    (
                        StatusCode::FORBIDDEN,
                        axum::Json(json!({ "code": 50013, "message": "Missing Permissions" })),
                    )
                }
            }),
        )
        .route(
            "/webhooks/wh-1/tok-1",
            post(move |axum::Json(body): axum::Json<Value>| {
                let log = Arc::clone(&dc_wh_c);
                async move {
                    log.lock().await.push(body.clone());
                    axum::Json(json!({
                        "id": format!("wh-msg-{}", log.lock().await.len()),
                        "channel_id": "ch-wh",
                        "content": body.get("content").and_then(|v| v.as_str()).unwrap_or(""),
                        "author": { "id": "wh-1", "username": "Alice", "bot": true }
                    }))
                }
            }),
        )
        .route(
            "/channels/{ch}/messages",
            post(
                move |AxumPath(ch): AxumPath<String>, axum::Json(body): axum::Json<Value>| {
                    let log = Arc::clone(&dc_ch_c);
                    async move {
                        log.lock().await.push(body.clone());
                        axum::Json(json!({
                            "id": format!("ch-msg-{}", log.lock().await.len()),
                            "channel_id": ch,
                            "content": body.get("content").and_then(|v| v.as_str()).unwrap_or(""),
                            "author": { "id": "app-1", "username": "Bot", "bot": true }
                        }))
                    }
                },
            ),
        );
    let dc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let dc_port = dc_listener.local_addr()?.port();
    let dc_srv = tokio::spawn(async move {
        let _ = axum::serve(dc_listener, dc_app).await;
    });
    let dcb = DiscordBotClient::with_api_base(
        "tok".into(),
        "app-1".into(),
        "贴贴 Bot".into(),
        format!("http://127.0.0.1:{dc_port}"),
        db.clone(),
    );

    // --- 3. Mock Matrix Homeserver + Federation Server ---
    let fed = MatrixFederationServer::new(
        MatrixFederationConfig {
            server_name: "puppets.local".to_string(),
            signing_key_path: dir
                .path()
                .join("puppets_media.key")
                .to_string_lossy()
                .to_string(),
            ..Default::default()
        },
        db.clone(),
        http.clone(),
    )
    .await?;

    let remote_db = Database::open(dir.path().join("rem_media.db"))?;
    remote_db.init_all().await?;
    let remote_store = FederationStore::new(remote_db);
    remote_store.init().await?;
    let remote_keys = SigningKeyManager::load_or_generate(
        "remote.local".to_string(),
        &dir.path().join("remote_media.key"),
        "rm1".to_string(),
        remote_store,
        http.clone(),
        vec![],
    )?;

    let room_id = "!mediaroom:remote.local";
    let creator = "@admin:remote.local";
    let mut create_pdu = json!({
        "room_id": room_id,
        "sender": creator,
        "type": "m.room.create",
        "state_key": "",
        "origin": "remote.local",
        "origin_server_ts": now_millis() - 5000,
        "depth": 1,
        "auth_events": [],
        "prev_events": [],
        "content": { "room_version": "10", "creator": creator }
    });
    let create_id = remote_keys.hash_and_sign_pdu(&mut create_pdu, "10")?;
    let mut pl_pdu = json!({
        "room_id": room_id,
        "sender": creator,
        "type": "m.room.power_levels",
        "state_key": "",
        "origin": "remote.local",
        "origin_server_ts": now_millis() - 4000,
        "depth": 2,
        "auth_events": [create_id.clone()],
        "prev_events": [create_id.clone()],
        "content": { "users": { creator: 100 }, "users_default": 0, "events_default": 0, "state_default": 50 }
    });
    let pl_id = remote_keys.hash_and_sign_pdu(&mut pl_pdu, "10")?;

    let puppet_pdus: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let bot_events: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let bot_event_types: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let pp_c = Arc::clone(&puppet_pdus);
    let be_c = Arc::clone(&bot_events);
    let bet_c = Arc::clone(&bot_event_types);
    let c_pdu = create_pdu.clone();
    let p_pdu = pl_pdu.clone();
    let c_id = create_id.clone();
    let p_id = pl_id.clone();

    let mx_app = Router::new()
        .route(
            "/_matrix/client/v3/rooms/{room}/invite",
            post(|| async { axum::Json(json!({})) }),
        )
        .route(
            "/_matrix/client/v3/rooms/{room}/send/{ev_type}/{txn}",
            put(
                move |AxumPath((_, ev_type, _)): AxumPath<(String, String, String)>,
                      axum::Json(body): axum::Json<Value>| {
                    let log = Arc::clone(&be_c);
                    let types = Arc::clone(&bet_c);
                    async move {
                        types.lock().await.push(ev_type);
                        log.lock().await.push(body);
                        axum::Json(
                            json!({ "event_id": format!("$bot-ev-{}", log.lock().await.len()) }),
                        )
                    }
                },
            ),
        )
        .route(
            "/_matrix/media/v3/upload",
            post(|| async { axum::Json(json!({ "content_uri": "mxc://remote.local/uploaded1" })) }),
        )
        .route(
            "/mock-photo.jpg",
            get(|| async {
                (
                    [(axum::http::header::CONTENT_TYPE, "image/jpeg")],
                    vec![0xFFu8, 0xD8, 0xFF, 0xD9],
                )
            }),
        )
        .route(
            "/mock-sticker.webp",
            get(|| async {
                (
                    [(axum::http::header::CONTENT_TYPE, "image/webp")],
                    b"RIFF\x00\x00\x00\x00WEBPVP8 ".to_vec(),
                )
            }),
        )
        .route(
            "/_matrix/federation/v1/make_join/{room}/{user}",
            get(move |AxumPath((rm, user)): AxumPath<(String, String)>| {
                let c = c_id.clone();
                let p = p_id.clone();
                async move {
                    axum::Json(json!({
                        "room_version": "10",
                        "event": {
                            "room_id": rm,
                            "sender": user,
                            "type": "m.room.member",
                            "state_key": user,
                            "origin": "puppets.local",
                            "origin_server_ts": now_millis(),
                            "depth": 3,
                            "auth_events": [c, p],
                            "prev_events": [p],
                            "content": { "membership": "join" }
                        }
                    }))
                }
            }),
        )
        .route(
            "/_matrix/federation/v2/send_join/{room}/{ev}",
            put(move |axum::Json(join_pdu): axum::Json<Value>| {
                let cp = c_pdu.clone();
                let pp = p_pdu.clone();
                async move {
                    axum::Json(json!({
                        "origin": "remote.local",
                        "auth_chain": [cp, pp],
                        "state": [cp, pp, join_pdu]
                    }))
                }
            }),
        )
        .route(
            "/_matrix/federation/v1/send/{txn}",
            put(move |axum::Json(body): axum::Json<Value>| {
                let log = Arc::clone(&pp_c);
                async move {
                    if let Some(pdus) = body.get("pdus").and_then(|v| v.as_array()) {
                        for p in pdus {
                            if matches!(
                                p.get("type").and_then(|v| v.as_str()),
                                Some("m.room.message" | "m.sticker")
                            ) {
                                log.lock().await.push(p.clone());
                            }
                        }
                    }
                    axum::Json(json!({ "pdus": {} }))
                }
            }),
        );
    let mx_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let mx_port = mx_listener.local_addr()?.port();
    let mx_base = format!("http://127.0.0.1:{mx_port}");
    let mx_srv = tokio::spawn(async move {
        let _ = axum::serve(mx_listener, mx_app).await;
    });
    fed.keys
        .set_endpoint_override("remote.local", &mx_base)
        .await;

    let mx_puppet = MatrixUserBotClient::new(
        mx_base.clone(),
        "mx-token".into(),
        "https://bot.local".into(),
        dir.path().join("mx_puppet_media.json"),
    );
    mx_puppet.set_federation(Arc::clone(&fed)).await;

    let mx_fallback = MatrixUserBotClient::new(
        mx_base.clone(),
        "mx-token".into(),
        "https://bot.local".into(),
        dir.path().join("mx_fallback_media.json"),
    );

    // Bridge telegram:-1001 <-> matrix:!mediaroom:remote.local <-> discord-bot:ch-wh <-> discord-bot:ch-nowh <-> telegram:-2002
    db.register_bridge("telegram", "-1001", "matrix", room_id)
        .await?;
    db.register_bridge("telegram", "-1001", "discord-bot", "ch-wh")
        .await?;
    db.register_bridge("telegram", "-1001", "discord-bot", "ch-nowh")
        .await?;
    db.register_bridge("telegram", "-1001", "telegram", "-2002")
        .await?;

    let clients = ClientSet::new(db.clone(), None);
    clients.register_client(Arc::clone(&tg) as _).await;
    clients.register_client(dcb as _).await;
    clients.register_client(mx_puppet as _).await;

    // 4a. Bridge photo-only message from Telegram -> Matrix puppet, Discord webhook, Discord non-webhook, Telegram
    let photo_url = format!("{mx_base}/mock-photo.jpg");
    let mut photo_only_msg = tg_photo_only.clone();
    photo_only_msg.media.as_mut().unwrap().url = photo_url.clone();
    let bridged_photo_only = clients.bridge_message(photo_only_msg).await;

    // Matrix puppet: ONLY sends 1 m.image event, NO extra m.text event containing `[图片]`
    {
        let pdus = puppet_pdus.lock().await;
        assert_eq!(pdus.len(), 1, "expected only media PDU, got {pdus:?}");
        assert_eq!(pdus[0]["content"]["msgtype"], "m.image");
    }
    let mx_photo_res = bridged_photo_only
        .iter()
        .find(|m| m.client_name == "matrix")
        .expect("matrix bridged result");
    assert_eq!(
        mx_photo_res.media_message_id.as_deref(),
        Some(mx_photo_res.message_id.as_str())
    );
    assert_eq!(mx_photo_res.text, "");

    // Discord webhook puppet: sends just the media URL without `[图片]` or sender prefix
    {
        let wh = dc_webhook_posts.lock().await;
        assert_eq!(wh.len(), 1);
        assert_eq!(wh[0]["content"], photo_url);
        assert_eq!(wh[0]["username"], "Alice");
    }
    // Discord non-webhook fallback: keeps `alice\_tg: [图片]  <url>`
    {
        let ch = dc_channel_posts.lock().await;
        assert_eq!(ch.len(), 1);
        assert_eq!(ch[0]["content"], format!("alice\\_tg: [图片]  {photo_url}"));
    }
    // Telegram non-puppet destination: keeps `Alice: [图片] `
    {
        let tg_photos = tg_sent_photos.lock().await;
        assert_eq!(tg_photos.len(), 1);
        assert_eq!(tg_photos[0]["caption"], "Alice: [图片] ");
    }

    // 4b. Bridge Telegram forwarded photo with caption (assembled directly from Telegram forward_origin)
    puppet_pdus.lock().await.clear();
    dc_webhook_posts.lock().await.clear();
    dc_channel_posts.lock().await.clear();
    tg_sent_photos.lock().await.clear();

    let mut fwd_photo_msg = tg
        .transform_message(&json!({
            "message_id": 13,
            "date": 1700000004,
            "chat": { "id": -1001, "type": "supergroup" },
            "from": { "id": 101, "first_name": "Alice", "username": "alice_tg" },
            "forward_origin": { "type": "channel", "chat": { "id": -1009, "title": "新闻频道" } },
            "caption": "好看的图",
            "photo": [{ "file_id": "fid-2", "file_unique_id": "uniq-2", "width": 100, "height": 100, "file_size": 1234 }]
        }))
        .await;
    assert_eq!(
        fwd_photo_msg.bridging_prefix.as_deref(),
        Some("[转发自 新闻频道] ")
    );
    assert_eq!(
        fwd_photo_msg.media_bridging_prefix.as_deref(),
        Some("[图片] ")
    );
    fwd_photo_msg.media.as_mut().unwrap().url = photo_url.clone();
    clients.bridge_message(fwd_photo_msg).await;

    // Matrix puppet: m.image + m.text with `[转发自 新闻频道] 好看的图` (keeps `[转发自 ...]`, omits `[图片]`)
    {
        let pdus = puppet_pdus.lock().await;
        assert_eq!(pdus.len(), 2, "expected media + caption PDUs, got {pdus:?}");
        assert_eq!(pdus[0]["content"]["msgtype"], "m.image");
        assert_eq!(pdus[1]["content"]["msgtype"], "m.text");
        assert_eq!(pdus[1]["content"]["body"], "[转发自 新闻频道] 好看的图");
    }
    // Discord webhook puppet: `[转发自 新闻频道] 好看的图 <url>` (keeps `[转发自 ...]`, omits `[图片]`)
    {
        let wh = dc_webhook_posts.lock().await;
        assert_eq!(wh.len(), 1);
        assert_eq!(
            wh[0]["content"],
            format!("[转发自 新闻频道] 好看的图 {photo_url}")
        );
    }
    // Discord non-webhook fallback: `alice\_tg: [转发自 新闻频道] [图片] 好看的图 <url>`
    {
        let ch = dc_channel_posts.lock().await;
        assert_eq!(ch.len(), 1);
        assert_eq!(
            ch[0]["content"],
            format!("alice\\_tg: [转发自 新闻频道] [图片] 好看的图 {photo_url}")
        );
    }
    // Telegram non-puppet: `Alice: [转发自 新闻频道] [图片] 好看的图`
    {
        let tg_photos = tg_sent_photos.lock().await;
        assert_eq!(tg_photos.len(), 1);
        assert_eq!(
            tg_photos[0]["caption"],
            "Alice: [转发自 新闻频道] [图片] 好看的图"
        );
    }

    // 4e. Verify Telegram non-native prefixes/formats: custom_emoji, has_media_spoiler, spoiler entity, poll
    let tg_custom_fwd = tg
        .transform_message(&json!({
            "message_id": 14,
            "date": 1700000005,
            "chat": { "id": -1001, "type": "supergroup" },
            "from": { "id": 101, "first_name": "Alice" },
            "forward_from": { "id": 202, "first_name": "Bob", "last_name": "Smith" },
            "text": "hi 😀",
            "entities": [{ "type": "custom_emoji", "offset": 3, "length": 2, "custom_emoji_id": "999" }]
        }))
        .await;
    assert_eq!(
        tg_custom_fwd.bridging_prefix.as_deref(),
        Some("[转发自 Bob Smith] [点击 emoji 查看对应自定义表情] ")
    );
    puppet_pdus.lock().await.clear();
    clients.bridge_message(tg_custom_fwd).await;
    {
        let pdus = puppet_pdus.lock().await;
        assert_eq!(pdus.len(), 1);
        assert_eq!(
            pdus[0]["content"]["body"],
            "[转发自 Bob Smith] [点击 emoji 查看对应自定义表情] hi 😀"
        );
    }

    let tg_spoiler_photo = tg
        .transform_message(&json!({
            "message_id": 15,
            "date": 1700000006,
            "chat": { "id": -1001, "type": "supergroup" },
            "from": { "id": 101, "first_name": "Alice" },
            "has_media_spoiler": true,
            "photo": [{ "file_id": "fid-sp", "file_unique_id": "uniq-sp", "width": 100, "height": 100, "file_size": 1234 }]
        }))
        .await;
    assert!(tg_spoiler_photo.media.is_none());
    assert!(tg_spoiler_photo
        .bridging_prefix
        .as_deref()
        .is_some_and(|s| s.starts_with("[带有内容警告的媒体] https://bot.test/f/uniq-sp.")));

    let tg_spoiler_text = tg
        .transform_message(&json!({
            "message_id": 16,
            "date": 1700000007,
            "chat": { "id": -1001, "type": "supergroup" },
            "from": { "id": 101, "first_name": "Alice" },
            "text": "ab secret cd",
            "entities": [{ "type": "spoiler", "offset": 3, "length": 6 }]
        }))
        .await;
    assert_eq!(tg_spoiler_text.text, "ab ██████ cd");
    assert!(tg_spoiler_text
        .entities
        .as_ref()
        .and_then(|e| e.first())
        .and_then(|e| e.url.as_deref())
        .is_some_and(|u| u.starts_with("https://httpbin.org/base64/")));

    let tg_poll = tg
        .transform_message(&json!({
            "message_id": 17,
            "date": 1700000008,
            "chat": { "id": -1001, "type": "supergroup" },
            "from": { "id": 101, "first_name": "Alice" },
            "poll": {
                "is_anonymous": false,
                "question": "晚饭吃啥",
                "options": [
                    { "text": "拉面", "voter_count": 3 },
                    { "text": "寿司", "voter_count": 2 }
                ],
                "total_voter_count": 5
            }
        }))
        .await;
    assert!(tg_poll.text.starts_with("[投票] 晚饭吃啥"));
    assert!(tg_poll.text.contains("- 拉面 (3 人投票)"));
    assert!(tg_poll.text.contains("5 人已投票"));

    let _ = tg_photo_caption;

    // 4c. Bridge TGS animated sticker (no media attachment): puppet still preserves the link prefix
    puppet_pdus.lock().await.clear();
    dc_webhook_posts.lock().await.clear();
    clients.bridge_message(tg_tgs_sticker).await;
    {
        let pdus = puppet_pdus.lock().await;
        assert_eq!(pdus.len(), 1);
        assert_eq!(
            pdus[0]["content"]["body"],
            "[😀 TGS 贴纸] https://bot.test/tgsuniq/uniq-tgs "
        );
    }
    {
        let wh = dc_webhook_posts.lock().await;
        assert_eq!(wh.len(), 1);
        assert_eq!(
            wh[0]["content"],
            "[😀 TGS 贴纸] https://bot.test/tgsuniq/uniq-tgs"
        );
    }

    // 4d. Matrix non-puppet fallback mode still keeps `Alice: [图片] ` text message after media
    mx_fallback
        .send_message(MessageToSend {
            client_name: "matrix".to_string(),
            chat_id: room_id.to_string(),
            text: String::new(),
            media: Some(GenericMedia {
                media_type: MediaType::Photo,
                url: photo_url.clone(),
                thumbnail: None,
                mime_type: "image/jpeg".to_string(),
                filename: None,
                size: 4,
                width: Some(10),
                height: Some(10),
                telegram_file_id: None,
                is_animation: None,
                raw_data: None,
            }),
            media_bridging_prefix: Some("[图片] ".to_string()),
            bridged_message: Some(Box::new(GenericMessage {
                user_id: "101".to_string(),
                user_display_name: Some("Alice".to_string()),
                ..Default::default()
            })),
            ..Default::default()
        })
        .await?;
    {
        let evs = bot_events.lock().await;
        assert_eq!(evs.len(), 2, "fallback bot should send media + text: {evs:?}");
        assert_eq!(evs[0]["msgtype"], "m.image");
        assert_eq!(evs[1]["msgtype"], "m.text");
        assert_eq!(evs[1]["body"], "Alice: [图片] ");
    }

    // 4d-sticker: Static image sticker -> both Matrix Federation puppet and fallback bot MUST send
    // event type `m.sticker` (NOT `m.room.message` with `msgtype: "m.sticker"`), with no `msgtype` field.
    let sticker_url = format!("{mx_base}/mock-sticker.webp");
    puppet_pdus.lock().await.clear();
    clients
        .bridge_message(GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-1001".to_string(),
            message_id: "tg-sticker-99".to_string(),
            user_id: "101".to_string(),
            user_display_name: Some("Alice".to_string()),
            text: String::new(),
            media: Some(GenericMedia {
                media_type: MediaType::Sticker,
                url: sticker_url.clone(),
                thumbnail: None,
                mime_type: "image/webp".to_string(),
                filename: Some("cat.webp".to_string()),
                size: 16,
                width: Some(512),
                height: Some(512),
                telegram_file_id: None,
                is_animation: Some(false),
                raw_data: None,
            }),
            media_bridging_prefix: Some("[贴纸] ".to_string()),
            ..Default::default()
        })
        .await;
    {
        let pdus = puppet_pdus.lock().await;
        assert_eq!(pdus.len(), 1, "expected only m.sticker PDU, got {pdus:?}");
        assert_eq!(pdus[0]["type"], "m.sticker");
        assert!(
            pdus[0]["content"].get("msgtype").is_none(),
            "m.sticker content must not contain msgtype: {:?}",
            pdus[0]["content"]
        );
        assert!(pdus[0]["content"].get("filename").is_none());
        assert_eq!(pdus[0]["content"]["info"]["mimetype"], "image/webp");
    }

    bot_events.lock().await.clear();
    bot_event_types.lock().await.clear();
    mx_fallback
        .send_message(MessageToSend {
            client_name: "matrix".to_string(),
            chat_id: room_id.to_string(),
            text: String::new(),
            media: Some(GenericMedia {
                media_type: MediaType::Sticker,
                url: sticker_url,
                thumbnail: None,
                mime_type: "image/webp".to_string(),
                filename: Some("cat.webp".to_string()),
                size: 16,
                width: Some(512),
                height: Some(512),
                telegram_file_id: None,
                is_animation: Some(false),
                raw_data: None,
            }),
            media_bridging_prefix: Some("[贴纸] ".to_string()),
            bridged_message: Some(Box::new(GenericMessage {
                user_id: "101".to_string(),
                user_display_name: Some("Alice".to_string()),
                ..Default::default()
            })),
            ..Default::default()
        })
        .await?;
    {
        let types = bot_event_types.lock().await;
        let evs = bot_events.lock().await;
        assert_eq!(types[0], "m.sticker");
        assert!(evs[0].get("msgtype").is_none());
        assert!(evs[0].get("filename").is_none());
        assert_eq!(evs[0]["info"]["mimetype"], "image/webp");
    }

    // 4f. Multi-photo/video album (Telegram media_group_id) -> Matrix sends all attachments first, then caption once
    {
        let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel();
        let debounce = std::time::Duration::from_millis(60);
        tg.dispatch_incoming_message(
            &json!({
                "message_id": 21,
                "date": 1700000010,
                "chat": { "id": -1001, "type": "supergroup" },
                "from": { "id": 101, "first_name": "Alice", "username": "alice_tg" },
                "media_group_id": "album-99",
                "caption": "周末出游",
                "photo": [{ "file_id": "alb-1", "file_unique_id": "u-alb-1", "width": 100, "height": 100, "file_size": 100 }]
            }),
            &ev_tx,
            debounce,
        )
        .await;
        tg.dispatch_incoming_message(
            &json!({
                "message_id": 22,
                "date": 1700000010,
                "chat": { "id": -1001, "type": "supergroup" },
                "from": { "id": 101, "first_name": "Alice", "username": "alice_tg" },
                "media_group_id": "album-99",
                "photo": [{ "file_id": "alb-2", "file_unique_id": "u-alb-2", "width": 100, "height": 100, "file_size": 100 }]
            }),
            &ev_tx,
            debounce,
        )
        .await;
        tg.dispatch_incoming_message(
            &json!({
                "message_id": 23,
                "date": 1700000010,
                "chat": { "id": -1001, "type": "supergroup" },
                "from": { "id": 101, "first_name": "Alice", "username": "alice_tg" },
                "media_group_id": "album-99",
                "video": { "file_id": "alb-3", "file_unique_id": "u-alb-3", "mime_type": "video/mp4", "width": 320, "height": 240, "file_size": 500 }
            }),
            &ev_tx,
            debounce,
        )
        .await;

        let merged = tokio::time::timeout(std::time::Duration::from_secs(2), ev_rx.recv())
            .await?
            .expect("merged media group event");
        let mut album_msg = match merged {
            ClientEvent::Message(m) => m,
            other => panic!("expected ClientEvent::Message, got {other:?}"),
        };
        assert_eq!(album_msg.text, "周末出游");
        assert!(album_msg.media.is_some());
        assert_eq!(album_msg.extra_media.len(), 2);

        album_msg.media.as_mut().unwrap().url = photo_url.clone();
        album_msg.extra_media[0].url = format!("{photo_url}?2");
        album_msg.extra_media[1].url = format!("{photo_url}?3");

        puppet_pdus.lock().await.clear();
        dc_webhook_posts.lock().await.clear();
        clients.bridge_message(album_msg).await;

        // Matrix puppet: m.image, m.image, m.video, then ONE m.text caption at the end!
        let pdus = puppet_pdus.lock().await;
        assert_eq!(pdus.len(), 4, "expected 3 media + 1 caption PDU, got {pdus:?}");
        assert_eq!(pdus[0]["content"]["msgtype"], "m.image");
        assert_eq!(pdus[1]["content"]["msgtype"], "m.image");
        assert_eq!(pdus[2]["content"]["msgtype"], "m.video");
        assert_eq!(pdus[3]["content"]["msgtype"], "m.text");
        assert_eq!(pdus[3]["content"]["body"], "周末出游");

        // Discord webhook puppet: all 3 media URLs + caption in one message without `[图片]`
        let wh = dc_webhook_posts.lock().await;
        assert_eq!(wh.len(), 1);
        assert_eq!(
            wh[0]["content"],
            format!("周末出游 {photo_url} {photo_url}?2 {photo_url}?3")
        );
    }

    // Captionless multi-photo album -> Matrix puppet sends only the 2 m.image events, no extra text
    {
        let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel();
        let debounce = std::time::Duration::from_millis(60);
        tg.dispatch_incoming_message(
            &json!({
                "message_id": 24,
                "date": 1700000011,
                "chat": { "id": -1001, "type": "supergroup" },
                "from": { "id": 101, "first_name": "Alice", "username": "alice_tg" },
                "media_group_id": "album-100",
                "photo": [{ "file_id": "alb-4", "file_unique_id": "u-alb-4", "width": 100, "height": 100, "file_size": 100 }]
            }),
            &ev_tx,
            debounce,
        )
        .await;
        tg.dispatch_incoming_message(
            &json!({
                "message_id": 25,
                "date": 1700000011,
                "chat": { "id": -1001, "type": "supergroup" },
                "from": { "id": 101, "first_name": "Alice", "username": "alice_tg" },
                "media_group_id": "album-100",
                "photo": [{ "file_id": "alb-5", "file_unique_id": "u-alb-5", "width": 100, "height": 100, "file_size": 100 }]
            }),
            &ev_tx,
            debounce,
        )
        .await;
        let merged = tokio::time::timeout(std::time::Duration::from_secs(2), ev_rx.recv())
            .await?
            .expect("merged captionless album");
        let mut album_msg = match merged {
            ClientEvent::Message(m) => m,
            other => panic!("expected ClientEvent::Message, got {other:?}"),
        };
        album_msg.media.as_mut().unwrap().url = photo_url.clone();
        album_msg.extra_media[0].url = format!("{photo_url}?5");

        puppet_pdus.lock().await.clear();
        clients.bridge_message(album_msg).await;
        let pdus = puppet_pdus.lock().await;
        assert_eq!(pdus.len(), 2, "expected only 2 media PDUs, got {pdus:?}");
        assert_eq!(pdus[0]["content"]["msgtype"], "m.image");
        assert_eq!(pdus[1]["content"]["msgtype"], "m.image");
    }

    // Non-puppet Matrix fallback also sends all media first, then 1 caption text at the end
    bot_events.lock().await.clear();
    mx_fallback
        .send_message(MessageToSend {
            client_name: "matrix".to_string(),
            chat_id: room_id.to_string(),
            text: "两张图".to_string(),
            media: Some(GenericMedia {
                media_type: MediaType::Photo,
                url: photo_url.clone(),
                thumbnail: None,
                mime_type: "image/jpeg".to_string(),
                filename: None,
                size: 4,
                width: Some(10),
                height: Some(10),
                telegram_file_id: None,
                is_animation: None,
                raw_data: None,
            }),
            extra_media: vec![GenericMedia {
                media_type: MediaType::Photo,
                url: photo_url,
                thumbnail: None,
                mime_type: "image/jpeg".to_string(),
                filename: None,
                size: 4,
                width: Some(10),
                height: Some(10),
                telegram_file_id: None,
                is_animation: None,
                raw_data: None,
            }],
            media_bridging_prefix: Some("[图片] ".to_string()),
            bridged_message: Some(Box::new(GenericMessage {
                user_id: "101".to_string(),
                user_display_name: Some("Alice".to_string()),
                ..Default::default()
            })),
            ..Default::default()
        })
        .await?;
    {
        let evs = bot_events.lock().await;
        assert_eq!(evs.len(), 3, "fallback bot should send 2 media + 1 text: {evs:?}");
        assert_eq!(evs[0]["msgtype"], "m.image");
        assert_eq!(evs[1]["msgtype"], "m.image");
        assert_eq!(evs[2]["msgtype"], "m.text");
        assert_eq!(evs[2]["body"], "Alice: [图片] 两张图");
    }

    tg_srv.abort();
    dc_srv.abort();
    mx_srv.abort();
    Ok(())
}

#[tokio::test]
async fn telegram_bot_puppeting_command_send_edit_reaction_and_fallback() -> Result<()> {
    use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
    use axum::extract::Path as AxumPath;
    use axum::routing::post;
    use axum::Router;

    let dir = tempdir()?;
    let db = Database::open(dir.path().join("tg_puppet.db"))?;
    db.init_all().await?;

    let host_calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let puppet_calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let puppet_fail_send = Arc::new(AtomicBool::new(false));
    let next_msg_id = Arc::new(AtomicI64::new(500));

    let hc = Arc::clone(&host_calls);
    let pc = Arc::clone(&puppet_calls);
    let pfs = Arc::clone(&puppet_fail_send);
    let mid_gen = Arc::clone(&next_msg_id);

    let tg_app = Router::new().route(
        "/bot{token}/{method}",
        post(
            move |AxumPath((token, method)): AxumPath<(String, String)>,
                  axum::Json(body): axum::Json<Value>| {
                let hc = Arc::clone(&hc);
                let pc = Arc::clone(&pc);
                let pfs = Arc::clone(&pfs);
                let mid_gen = Arc::clone(&mid_gen);
                async move {
                    let is_puppet = token == "123456:PUPPET_TOK";
                    if is_puppet {
                        pc.lock().await.push((method.clone(), body.clone()));
                    } else {
                        hc.lock().await.push((method.clone(), body.clone()));
                    }
                    match method.as_str() {
                        "getMe" => {
                            let uname = if is_puppet {
                                "alice_puppet_bot"
                            } else {
                                "tietie_host_bot"
                            };
                            axum::Json(json!({
                                "ok": true,
                                "result": { "id": if is_puppet { 123456 } else { 9999 }, "is_bot": true, "first_name": uname, "username": uname }
                            }))
                        }
                        "getChat" => {
                            let cid = body.get("chat_id").and_then(|v| v.as_str()).unwrap_or("");
                            if is_puppet && cid == "-100999" {
                                axum::Json(json!({
                                    "ok": false,
                                    "error_code": 403,
                                    "description": "Forbidden: bot is not a member of the supergroup chat"
                                }))
                            } else {
                                axum::Json(json!({
                                    "ok": true,
                                    "result": { "id": -1001, "type": "supergroup", "title": "Test Group" }
                                }))
                            }
                        }
                        "sendMessage" | "sendPhoto" | "sendSticker" => {
                            if is_puppet && pfs.load(Ordering::SeqCst) {
                                return axum::Json(json!({
                                    "ok": false,
                                    "error_code": 400,
                                    "description": "Bad Request: wrong file identifier/http url specified"
                                }));
                            }
                            let id = mid_gen.fetch_add(1, Ordering::SeqCst);
                            axum::Json(json!({
                                "ok": true,
                                "result": {
                                    "message_id": id,
                                    "chat": { "id": -1001, "type": "supergroup" },
                                    "date": 1700000000,
                                    "text": body.get("text").and_then(|v| v.as_str()).unwrap_or("")
                                }
                            }))
                        }
                        "editMessageText" | "editMessageMedia" | "setMessageReaction" | "deleteMessage" => {
                            axum::Json(json!({ "ok": true, "result": true }))
                        }
                        _ => axum::Json(json!({ "ok": true, "result": {} })),
                    }
                }
            },
        ),
    );
    let tg_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let tg_port = tg_listener.local_addr()?.port();
    let tg_srv = tokio::spawn(async move {
        let _ = axum::serve(tg_listener, tg_app).await;
    });

    let tg = TelegramBotClient::with_api_root(
        "9999:HOST_TOK".into(),
        format!("http://127.0.0.1:{tg_port}"),
        "https://bot.test".into(),
        db.clone(),
    );
    let mock_mx = MockClient::new("matrix");

    db.register_bridge("matrix", "!room:m", "telegram", "-1001")
        .await?;
    let clients = ClientSet::new(db.clone(), None);
    clients.register_client(Arc::clone(&tg) as _).await;
    clients.register_client(Arc::clone(&mock_mx) as _).await;

    let ctx = CommandContext {
        config: Arc::new(AppConfig::default()),
        db: db.clone(),
        clients: Arc::clone(&clients),
        telegram: Some(Arc::clone(&tg)),
        http: reqwest::Client::new(),
        js_commands: None,
    };

    // 1. Matrix user Alice configures Telegram puppet via /puppet <token>; command must NOT bridge token to Telegram
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!room:m".to_string(),
            message_id: "mx-cmd-1".to_string(),
            user_id: "@alice:m".to_string(),
            user_display_name: Some("Alice".to_string()),
            text: "/puppet 123456:PUPPET_TOK".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        db.get_puppet("matrix", "@alice:m", "telegram")
            .await?
            .as_deref(),
        Some("123456:PUPPET_TOK")
    );
    assert!(
        host_calls
            .lock()
            .await
            .iter()
            .all(|(m, _)| m != "sendMessage"),
        "token command must never be bridged to Telegram"
    );
    assert!(mock_mx
        .sent
        .lock()
        .await
        .iter()
        .any(|m| m.text.contains("@alice_puppet_bot")));

    // 2. Alice sends a text message -> sent via puppet bot WITHOUT "Alice: " prefix
    puppet_calls.lock().await.clear();
    host_calls.lock().await.clear();
    let bridged_txt = clients
        .bridge_message(GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!room:m".to_string(),
            message_id: "mx-m1".to_string(),
            user_id: "@alice:m".to_string(),
            user_display_name: Some("Alice".to_string()),
            text: "hello from matrix".to_string(),
            ..Default::default()
        })
        .await;
    assert_eq!(bridged_txt.len(), 1);
    {
        let pc = puppet_calls.lock().await;
        assert!(pc.iter().any(|(m, _)| m == "getChat"));
        let send = pc
            .iter()
            .find(|(m, _)| m == "sendMessage")
            .expect("puppet sendMessage");
        assert_eq!(send.1["text"], "hello from matrix");
    }
    assert!(host_calls.lock().await.is_empty());

    // 3. Alice edits her message -> edited via the SAME puppet bot WITHOUT "Alice: " prefix
    puppet_calls.lock().await.clear();
    clients
        .bridge_edited_message(GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!room:m".to_string(),
            message_id: "mx-m1".to_string(),
            user_id: "@alice:m".to_string(),
            user_display_name: Some("Alice".to_string()),
            text: "edited text".to_string(),
            ..Default::default()
        })
        .await;
    {
        let pc = puppet_calls.lock().await;
        let edit = pc
            .iter()
            .find(|(m, _)| m == "editMessageText")
            .expect("puppet editMessageText");
        assert_eq!(edit.1["text"], "edited text");
    }

    // 4. Alice reacts -> reaction applied via puppet bot
    puppet_calls.lock().await.clear();
    clients
        .bridge_reaction(GenericMessageReaction {
            client_name: "matrix".to_string(),
            chat_id: "!room:m".to_string(),
            message_id: "mx-m1".to_string(),
            user_id: Some("@alice:m".to_string()),
            reaction: "👍".to_string(),
            ..Default::default()
        })
        .await;
    {
        let pc = puppet_calls.lock().await;
        assert!(pc.iter().any(|(m, _)| m == "setMessageReaction"));
    }

    // 5. Alice sends photo without caption + media_bridging_prefix -> puppet sends photo WITHOUT `[图片]` caption and uses URL (not host telegram_file_id)
    puppet_calls.lock().await.clear();
    clients
        .bridge_message(GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!room:m".to_string(),
            message_id: "mx-m2".to_string(),
            user_id: "@alice:m".to_string(),
            user_display_name: Some("Alice".to_string()),
            text: String::new(),
            media_bridging_prefix: Some("[图片] ".to_string()),
            media: Some(GenericMedia {
                media_type: MediaType::Photo,
                url: "https://bot.test/p.jpg".to_string(),
                thumbnail: None,
                mime_type: "image/jpeg".to_string(),
                filename: None,
                size: 100,
                width: Some(10),
                height: Some(10),
                telegram_file_id: Some("HOST_ONLY_FILE_ID".to_string()),
                is_animation: None,
                raw_data: None,
            }),
            ..Default::default()
        })
        .await;
    {
        let pc = puppet_calls.lock().await;
        let send_photo = pc
            .iter()
            .find(|(m, _)| m == "sendPhoto")
            .expect("puppet sendPhoto");
        assert_eq!(send_photo.1["photo"], "https://bot.test/p.jpg");
        assert!(send_photo.1.get("caption").is_none());
    }

    // 6. Alice sends sticker without extra text -> puppet sends ONLY sendSticker, no extra sendMessage
    puppet_calls.lock().await.clear();
    clients
        .bridge_message(GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!room:m".to_string(),
            message_id: "mx-m3".to_string(),
            user_id: "@alice:m".to_string(),
            user_display_name: Some("Alice".to_string()),
            text: String::new(),
            media_bridging_prefix: Some("[😀 贴纸] ".to_string()),
            media: Some(GenericMedia {
                media_type: MediaType::Sticker,
                url: "https://bot.test/s.webp".to_string(),
                thumbnail: None,
                mime_type: "image/webp".to_string(),
                filename: None,
                size: 100,
                width: Some(512),
                height: Some(512),
                telegram_file_id: Some("HOST_STICKER_FID".to_string()),
                is_animation: None,
                raw_data: None,
            }),
            ..Default::default()
        })
        .await;
    {
        let pc = puppet_calls.lock().await;
        assert_eq!(pc.len(), 1, "puppet sticker should not send extra text: {pc:?}");
        assert_eq!(pc[0].0, "sendSticker");
        assert_eq!(pc[0].1["sticker"], "https://bot.test/s.webp");
    }

    // 7. When puppet bot fails (cross-boundary error), automatically falls back to host bot with sender + media prefix
    puppet_calls.lock().await.clear();
    host_calls.lock().await.clear();
    puppet_fail_send.store(true, Ordering::SeqCst);
    clients
        .bridge_message(GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!room:m".to_string(),
            message_id: "mx-m4".to_string(),
            user_id: "@alice:m".to_string(),
            user_display_name: Some("Alice".to_string()),
            text: "fallback check".to_string(),
            ..Default::default()
        })
        .await;
    puppet_fail_send.store(false, Ordering::SeqCst);
    {
        let hc = host_calls.lock().await;
        let send = hc
            .iter()
            .find(|(m, _)| m == "sendMessage")
            .expect("host fallback sendMessage");
        assert_eq!(send.1["text"], "Alice: fallback check");
    }

    // 8. When puppet bot is not a member of a chat (-100999), getChat fails and host bot sends directly
    host_calls.lock().await.clear();
    tg.send_message(MessageToSend {
        client_name: "telegram".to_string(),
        chat_id: "-100999".to_string(),
        text: "not in group".to_string(),
        bridged_message: Some(Box::new(GenericMessage {
            client_name: "matrix".to_string(),
            user_id: "@alice:m".to_string(),
            user_display_name: Some("Alice".to_string()),
            ..Default::default()
        })),
        ..Default::default()
    })
    .await?;
    {
        let hc = host_calls.lock().await;
        assert_eq!(hc[0].0, "sendMessage");
        assert_eq!(hc[0].1["text"], "Alice: not in group");
    }

    // 8b. Incoming messages/reactions from managed puppet bots must be ignored (no echo back)
    assert!(
        tg.should_ignore_incoming_message(&json!({
            "message_id": 601,
            "chat": { "id": -1001, "type": "supergroup" },
            "from": { "id": 123456, "is_bot": true, "first_name": "AlicePuppet" },
            "text": "hello from matrix"
        }))
        .await
    );
    assert!(
        tg.should_ignore_incoming_user(Some(&json!({
            "id": 123456,
            "is_bot": true,
            "first_name": "AlicePuppet"
        })))
        .await
    );
    // Directly inserted DB puppet token is picked up dynamically when an incoming bot message arrives
    db.set_puppet("twitter", "3184828508", "telegram", "777888:DIRECT_DB_TOK")
        .await?;
    assert!(
        tg.should_ignore_incoming_message(&json!({
            "message_id": 602,
            "chat": { "id": -1001, "type": "supergroup" },
            "from": { "id": 777888, "is_bot": true, "first_name": "AstraPuppet" },
            "text": "echoed puppet msg"
        }))
        .await
    );
    // Human users replying to a puppet message, and unrelated third-party bots, are NOT ignored
    assert!(
        !tg.should_ignore_incoming_message(&json!({
            "message_id": 603,
            "chat": { "id": -1001, "type": "supergroup" },
            "from": { "id": 101, "is_bot": false, "first_name": "Human" },
            "reply_to_message": { "message_id": 601, "from": { "id": 123456, "is_bot": true } },
            "text": "replying to puppet"
        }))
        .await
    );
    assert!(
        !tg.should_ignore_incoming_message(&json!({
            "message_id": 604,
            "chat": { "id": -1001, "type": "supergroup" },
            "from": { "id": 555666, "is_bot": true, "first_name": "OtherBot" },
            "text": "unrelated bot"
        }))
        .await
    );

    // 9. /puppet clear removes puppet config and restores host bot sending
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!room:m".to_string(),
            message_id: "mx-cmd-2".to_string(),
            user_id: "@alice:m".to_string(),
            user_display_name: Some("Alice".to_string()),
            text: "/puppet clear".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert!(db.get_puppet("matrix", "@alice:m", "telegram").await?.is_none());

    puppet_calls.lock().await.clear();
    host_calls.lock().await.clear();
    clients
        .bridge_message(GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!room:m".to_string(),
            message_id: "mx-m5".to_string(),
            user_id: "@alice:m".to_string(),
            user_display_name: Some("Alice".to_string()),
            text: "after clear".to_string(),
            ..Default::default()
        })
        .await;
    assert!(puppet_calls.lock().await.is_empty());
    assert_eq!(host_calls.lock().await[0].1["text"], "Alice: after clear");

    tg_srv.abort();
    Ok(())
}

#[tokio::test]
async fn matrix_self_puppeting_command_send_edit_reaction_and_fallback() -> Result<()> {
    use axum::extract::Path as AxumPath;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::{get, post, put};
    use axum::Router;
    use tietie_bot::clients::matrix::federation::signing::{now_millis, SigningKeyManager};
    use tietie_bot::clients::matrix::federation::MatrixFederationServer;
    use tietie_bot::clients::GenericChatMember;
    use tietie_bot::config::MatrixFederationConfig;
    use tietie_bot::db::matrix_federation::FederationStore;

    let dir = tempdir()?;
    let http = reqwest::Client::new();
    let db = Database::open(dir.path().join("mx_self_puppet.db"))?;
    db.init_all().await?;

    let fed = MatrixFederationServer::new(
        MatrixFederationConfig {
            server_name: "puppets.local".to_string(),
            signing_key_path: dir.path().join("p_self.key").to_string_lossy().to_string(),
            ..Default::default()
        },
        db.clone(),
        http.clone(),
    )
    .await?;

    let remote_db = Database::open(dir.path().join("rem_self.db"))?;
    remote_db.init_all().await?;
    let remote_store = FederationStore::new(remote_db);
    remote_store.init().await?;
    let remote_keys = SigningKeyManager::load_or_generate(
        "remote.local".to_string(),
        &dir.path().join("r_self.key"),
        "rs1".to_string(),
        remote_store,
        http.clone(),
        vec![],
    )?;

    let room_id = "!mainroom:remote.local";
    let unjoined_room = "!otherroom:remote.local";
    let creator = "@admin:remote.local";
    let mut create_pdu = json!({
        "room_id": room_id,
        "sender": creator,
        "type": "m.room.create",
        "state_key": "",
        "origin": "remote.local",
        "origin_server_ts": now_millis() - 5000,
        "depth": 1,
        "auth_events": [],
        "prev_events": [],
        "content": { "room_version": "10", "creator": creator }
    });
    let create_id = remote_keys.hash_and_sign_pdu(&mut create_pdu, "10")?;
    let mut pl_pdu = json!({
        "room_id": room_id,
        "sender": creator,
        "type": "m.room.power_levels",
        "state_key": "",
        "origin": "remote.local",
        "origin_server_ts": now_millis() - 4000,
        "depth": 2,
        "auth_events": [create_id.clone()],
        "prev_events": [create_id.clone()],
        "content": { "users": { creator: 100 }, "users_default": 0, "events_default": 0, "state_default": 50 }
    });
    let pl_id = remote_keys.hash_and_sign_pdu(&mut pl_pdu, "10")?;

    // Track calls by bearer token: custom self-puppet vs main bot vs federation PDUs
    let self_puppet_events: Arc<Mutex<Vec<(String, String, Value)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let self_puppet_redacts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let bot_events: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let fed_pdus: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let fed_joined: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let sp_ev = Arc::clone(&self_puppet_events);
    let sp_red = Arc::clone(&self_puppet_redacts);
    let be = Arc::clone(&bot_events);
    let fp = Arc::clone(&fed_pdus);
    let fj = Arc::clone(&fed_joined);
    let c_pdu = create_pdu.clone();
    let p_pdu = pl_pdu.clone();
    let c_id = create_id.clone();
    let p_id = pl_id.clone();

    let mx_app = Router::new()
        .route(
            "/_matrix/client/v3/account/whoami",
            get(|headers: HeaderMap| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if auth == "Bearer syt_rikumi_tok" {
                    (
                        StatusCode::OK,
                        axum::Json(json!({ "user_id": "@rikumi:remote.local" })),
                    )
                } else {
                    (
                        StatusCode::UNAUTHORIZED,
                        axum::Json(json!({ "errcode": "M_UNKNOWN_TOKEN", "error": "Invalid token" })),
                    )
                }
            }),
        )
        .route(
            "/_matrix/client/v3/rooms/{room}/state/m.room.member/{uid}",
            get(|AxumPath((rm, _uid)): AxumPath<(String, String)>, headers: HeaderMap| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if auth == "Bearer syt_rikumi_tok" && rm == "!mainroom:remote.local" {
                    (StatusCode::OK, axum::Json(json!({ "membership": "join" })))
                } else {
                    (
                        StatusCode::FORBIDDEN,
                        axum::Json(json!({ "errcode": "M_FORBIDDEN", "error": "Not in room" })),
                    )
                }
            }),
        )
        .route(
            "/_matrix/client/v3/rooms/{room}/state",
            get(|| async {
                (
                    StatusCode::FORBIDDEN,
                    axum::Json(json!({ "errcode": "M_FORBIDDEN", "error": "Not in room" })),
                )
            }),
        )
        .route(
            "/_matrix/client/v3/rooms/{room}/invite",
            post(|| async { axum::Json(json!({})) }),
        )
        .route(
            "/_matrix/media/v3/upload",
            post(|headers: HeaderMap| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                let uri = if auth == "Bearer syt_rikumi_tok" {
                    "mxc://remote.local/self-uploaded"
                } else {
                    "mxc://remote.local/bot-uploaded"
                };
                axum::Json(json!({ "content_uri": uri }))
            }),
        )
        .route(
            "/img.jpg",
            get(|| async {
                (
                    [(axum::http::header::CONTENT_TYPE, "image/jpeg")],
                    vec![0xFFu8, 0xD8, 0xFF, 0xD9],
                )
            }),
        )
        .route(
            "/_matrix/client/v3/rooms/{room}/send/{ev_type}/{txn}",
            put(
                move |AxumPath((rm, ev_type, _txn)): AxumPath<(String, String, String)>,
                      headers: HeaderMap,
                      axum::Json(body): axum::Json<Value>| {
                    let sp_ev = Arc::clone(&sp_ev);
                    let be = Arc::clone(&be);
                    async move {
                        let auth = headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        if auth == "Bearer syt_rikumi_tok" {
                            let mut log = sp_ev.lock().await;
                            log.push((rm, ev_type, body));
                            let id = format!("$self-ev-{}", log.len());
                            axum::Json(json!({ "event_id": id }))
                        } else {
                            let mut log = be.lock().await;
                            log.push((ev_type, body));
                            let id = format!("$bot-ev-{}", log.len());
                            axum::Json(json!({ "event_id": id }))
                        }
                    }
                },
            ),
        )
        .route(
            "/_matrix/client/v3/rooms/{room}/redact/{ev}/{txn}",
            put(
                move |AxumPath((_rm, ev, _txn)): AxumPath<(String, String, String)>,
                      headers: HeaderMap| {
                    let sp_red = Arc::clone(&sp_red);
                    async move {
                        let auth = headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        if auth == "Bearer syt_rikumi_tok" {
                            sp_red.lock().await.push(ev);
                        }
                        axum::Json(json!({ "event_id": "$redact-1" }))
                    }
                },
            ),
        )
        .route(
            "/_matrix/federation/v1/make_join/{room}/{user}",
            get(move |AxumPath((rm, user)): AxumPath<(String, String)>| {
                let c = c_id.clone();
                let p = p_id.clone();
                let fj = Arc::clone(&fj);
                async move {
                    fj.lock().await.push(user.clone());
                    axum::Json(json!({
                        "room_version": "10",
                        "event": {
                            "room_id": rm,
                            "sender": user,
                            "type": "m.room.member",
                            "state_key": user,
                            "origin": "puppets.local",
                            "origin_server_ts": now_millis(),
                            "depth": 3,
                            "auth_events": [c, p],
                            "prev_events": [p],
                            "content": { "membership": "join" }
                        }
                    }))
                }
            }),
        )
        .route(
            "/_matrix/federation/v2/send_join/{room}/{ev}",
            put(move |axum::Json(join_pdu): axum::Json<Value>| {
                let cp = c_pdu.clone();
                let pp = p_pdu.clone();
                async move {
                    axum::Json(json!({
                        "origin": "remote.local",
                        "auth_chain": [cp, pp],
                        "state": [cp, pp, join_pdu]
                    }))
                }
            }),
        )
        .route(
            "/_matrix/federation/v1/send/{txn}",
            put(move |axum::Json(body): axum::Json<Value>| {
                let fp = Arc::clone(&fp);
                async move {
                    if let Some(pdus) = body.get("pdus").and_then(|v| v.as_array()) {
                        for p in pdus {
                            if p.get("type").and_then(|v| v.as_str()) == Some("m.room.message") {
                                fp.lock().await.push(p.clone());
                            }
                        }
                    }
                    axum::Json(json!({ "pdus": {} }))
                }
            }),
        );

    let mx_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let mx_port = mx_listener.local_addr()?.port();
    let mx_base = format!("http://127.0.0.1:{mx_port}");
    let mx_srv = tokio::spawn(async move {
        let _ = axum::serve(mx_listener, mx_app).await;
    });
    fed.keys
        .set_endpoint_override("remote.local", &mx_base)
        .await;

    let mx = MatrixUserBotClient::new(
        mx_base.clone(),
        "bot-tok".into(),
        "https://bot.local".into(),
        dir.path().join("mx_self_state.json"),
    );
    mx.set_database(db.clone()).await;
    mx.set_federation(Arc::clone(&fed)).await;

    let mock_tg = MockClient::new("telegram");
    db.register_bridge("telegram", "-1001", "matrix", room_id)
        .await?;
    let clients = ClientSet::new(db.clone(), None);
    clients.register_client(Arc::clone(&mock_tg) as _).await;
    clients.register_client(Arc::clone(&mx) as _).await;

    let ctx = CommandContext {
        config: Arc::new(AppConfig::default()),
        db: db.clone(),
        clients: Arc::clone(&clients),
        telegram: None,
        http: http.clone(),
        js_commands: None,
    };

    // 1. Telegram user Rikumi binds real Matrix self-puppet via `/puppet matrix <token> <home_server>`
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-1001".to_string(),
            message_id: "tg-cmd-1".to_string(),
            user_id: "432451705".to_string(),
            user_display_name: Some("Rikumi".to_string()),
            text: format!("/puppet matrix syt_rikumi_tok {mx_base}"),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        db.get_puppet("telegram", "432451705", "matrix")
            .await?
            .as_deref(),
        Some(format!("syt_rikumi_tok@{mx_base}").as_str())
    );
    // Token command must NEVER be bridged to Matrix
    assert!(self_puppet_events.lock().await.is_empty());
    assert!(fed_pdus.lock().await.is_empty());
    assert!(bot_events.lock().await.is_empty());
    assert!(mock_tg
        .sent
        .lock()
        .await
        .iter()
        .any(|m| m.text.contains("@rikumi:remote.local")));

    // 2. sync_chat_members skips pre-provisioning a federation puppet for Rikumi (who has a self-puppet),
    //    while still provisioning a federation puppet for Bob.
    mx.sync_chat_members(
        room_id,
        "telegram",
        &[
            GenericChatMember {
                client_name: "telegram".to_string(),
                chat_id: "-1001".to_string(),
                user_id: "432451705".to_string(),
                user_display_name: Some("Rikumi".to_string()),
                ..Default::default()
            },
            GenericChatMember {
                client_name: "telegram".to_string(),
                chat_id: "-1001".to_string(),
                user_id: "202".to_string(),
                user_display_name: Some("Bob".to_string()),
                ..Default::default()
            },
        ],
    )
    .await?;
    mx.flush_puppet_sync_queue().await;
    assert_eq!(
        fed_joined.lock().await.as_slice(),
        &["@_tietie_telegram_202:puppets.local".to_string()]
    );

    // 3. Rikumi sends text from Telegram -> sent via real Matrix self-puppet (NOT federation puppet), without "Rikumi: " prefix
    let bridged = clients
        .bridge_message(GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-1001".to_string(),
            message_id: "tg-m1".to_string(),
            user_id: "432451705".to_string(),
            user_display_name: Some("Rikumi".to_string()),
            text: "hello via self-puppet".to_string(),
            ..Default::default()
        })
        .await;
    assert_eq!(bridged.len(), 1);
    assert_eq!(bridged[0].user_id, "@rikumi:remote.local");
    {
        let evs = self_puppet_events.lock().await;
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].2["body"], "hello via self-puppet");
        assert_eq!(evs[0].2["mx.rkm.tietie-bot.message"], true);
    }
    assert!(fed_pdus.lock().await.is_empty());

    // 4. Rikumi sends 2 photos + caption -> self-puppet sends both images first, then 1 caption without `[图片] `
    self_puppet_events.lock().await.clear();
    let img_url = format!("{mx_base}/img.jpg");
    clients
        .bridge_message(GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-1001".to_string(),
            message_id: "tg-m2".to_string(),
            user_id: "432451705".to_string(),
            user_display_name: Some("Rikumi".to_string()),
            text: "两张风景".to_string(),
            media_bridging_prefix: Some("[图片] ".to_string()),
            media: Some(GenericMedia {
                media_type: MediaType::Photo,
                url: img_url.clone(),
                thumbnail: None,
                mime_type: "image/jpeg".to_string(),
                filename: None,
                size: 4,
                width: Some(10),
                height: Some(10),
                telegram_file_id: None,
                is_animation: None,
                raw_data: None,
            }),
            extra_media: vec![GenericMedia {
                media_type: MediaType::Photo,
                url: format!("{img_url}?2"),
                thumbnail: None,
                mime_type: "image/jpeg".to_string(),
                filename: None,
                size: 4,
                width: Some(10),
                height: Some(10),
                telegram_file_id: None,
                is_animation: None,
                raw_data: None,
            }],
            ..Default::default()
        })
        .await;
    {
        let evs = self_puppet_events.lock().await;
        assert_eq!(evs.len(), 3, "expected 2 images + 1 caption: {evs:?}");
        assert_eq!(evs[0].2["msgtype"], "m.image");
        assert_eq!(evs[0].2["url"], "mxc://remote.local/self-uploaded");
        assert_eq!(evs[1].2["msgtype"], "m.image");
        assert_eq!(evs[2].2["msgtype"], "m.text");
        assert_eq!(evs[2].2["body"], "两张风景");
    }

    // 5. Rikumi edits tg-m1 -> edited by the SAME real Matrix self-puppet
    self_puppet_events.lock().await.clear();
    clients
        .bridge_edited_message(GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-1001".to_string(),
            message_id: "tg-m1".to_string(),
            user_id: "432451705".to_string(),
            user_display_name: Some("Rikumi".to_string()),
            text: "edited via self-puppet".to_string(),
            ..Default::default()
        })
        .await;
    {
        let evs = self_puppet_events.lock().await;
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].2["m.relates_to"]["rel_type"], "m.replace");
        assert_eq!(evs[0].2["m.new_content"]["body"], "edited via self-puppet");
    }

    // 6. Rikumi reacts and retracts -> sent & redacted via real Matrix self-puppet (with echo marker)
    self_puppet_events.lock().await.clear();
    clients
        .bridge_reaction(GenericMessageReaction {
            client_name: "telegram".to_string(),
            chat_id: "-1001".to_string(),
            message_id: "tg-m1".to_string(),
            user_id: Some("432451705".to_string()),
            reaction: "❤️".to_string(),
            ..Default::default()
        })
        .await;
    {
        let evs = self_puppet_events.lock().await;
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].1, "m.reaction");
        assert_eq!(evs[0].2["mx.rkm.tietie-bot.message"], true);
    }
    clients
        .bridge_reaction(GenericMessageReaction {
            client_name: "telegram".to_string(),
            chat_id: "-1001".to_string(),
            message_id: "tg-m1".to_string(),
            user_id: Some("432451705".to_string()),
            reaction: "❤️".to_string(),
            is_retracted: Some(true),
            ..Default::default()
        })
        .await;
    assert_eq!(self_puppet_redacts.lock().await.len(), 1);

    // 7. In a room where Rikumi's real Matrix account is NOT joined, falls back cleanly to federation puppet
    self_puppet_events.lock().await.clear();
    fed_pdus.lock().await.clear();
    mx.send_message(MessageToSend {
        client_name: "matrix".to_string(),
        chat_id: unjoined_room.to_string(),
        text: "unjoined fallback".to_string(),
        bridged_message: Some(Box::new(GenericMessage {
            client_name: "telegram".to_string(),
            user_id: "432451705".to_string(),
            user_display_name: Some("Rikumi".to_string()),
            ..Default::default()
        })),
        ..Default::default()
    })
    .await?;
    assert!(self_puppet_events.lock().await.is_empty());
    assert_eq!(fed_pdus.lock().await.len(), 1);
    assert_eq!(
        fed_pdus.lock().await[0]["content"]["body"],
        "unjoined fallback"
    );

    // 8. `/puppet clear matrix` removes self-puppet and falls back to federation puppet
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-1001".to_string(),
            message_id: "tg-cmd-2".to_string(),
            user_id: "432451705".to_string(),
            user_display_name: Some("Rikumi".to_string()),
            text: "/puppet clear matrix".to_string(),
            ..Default::default()
        },
    )
    .await;
    assert!(db
        .get_puppet("telegram", "432451705", "matrix")
        .await?
        .is_none());

    self_puppet_events.lock().await.clear();
    fed_pdus.lock().await.clear();
    clients
        .bridge_message(GenericMessage {
            client_name: "telegram".to_string(),
            chat_id: "-1001".to_string(),
            message_id: "tg-m3".to_string(),
            user_id: "432451705".to_string(),
            user_display_name: Some("Rikumi".to_string()),
            text: "after clear -> federation".to_string(),
            ..Default::default()
        })
        .await;
    assert!(self_puppet_events.lock().await.is_empty());
    assert_eq!(fed_pdus.lock().await.len(), 1);
    assert_eq!(
        fed_pdus.lock().await[0]["content"]["body"],
        "after clear -> federation"
    );

    mx_srv.abort();
    Ok(())
}

/// Incoming XChat messages that cannot be opened yet must not be lost.
mod xchat_receive {
    use super::*;

    const CONV: &str = "g9001";
    const SELF_UID: &str = "10001";
    const SENDER_UID: &str = "20002";
    const MEDIA_HASH_KEY: &str = "mhkey-1";

    fn field_header(buf: &mut Vec<u8>, ftype: u8, id: i16) {
        buf.push(ftype);
        buf.extend_from_slice(&id.to_be_bytes());
    }

    fn w_str(buf: &mut Vec<u8>, id: i16, s: &str) {
        field_header(buf, 11, id);
        buf.extend_from_slice(&(s.len() as i32).to_be_bytes());
        buf.extend_from_slice(s.as_bytes());
    }

    fn w_i32(buf: &mut Vec<u8>, id: i16, v: i32) {
        field_header(buf, 8, id);
        buf.extend_from_slice(&v.to_be_bytes());
    }

    fn w_i64(buf: &mut Vec<u8>, id: i16, v: i64) {
        field_header(buf, 10, id);
        buf.extend_from_slice(&v.to_be_bytes());
    }

    /// A field whose value is a struct: `body` holds the struct's fields and
    /// the stop byte that ends it.
    fn w_struct(buf: &mut Vec<u8>, id: i16, body: &[u8]) {
        field_header(buf, 12, id);
        buf.extend_from_slice(body);
        buf.push(0);
    }

    fn png() -> Vec<u8> {
        vec![
            0x89u8, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H',
            b'D', b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xDE,
        ]
    }

    /// Image-only message contents: one media attachment, no attachment id.
    fn media_contents() -> Vec<u8> {
        let mut media = Vec::new();
        w_str(&mut media, 1, MEDIA_HASH_KEY);
        let mut dims = Vec::new();
        w_i64(&mut dims, 1, 1);
        w_i64(&mut dims, 2, 1);
        w_struct(&mut media, 2, &dims);
        w_i32(&mut media, 3, 1);
        w_i64(&mut media, 5, 33);
        w_str(&mut media, 6, "photo.png");

        let mut attachment = Vec::new();
        w_struct(&mut attachment, 1, &media);

        let mut contents = Vec::new();
        field_header(&mut contents, 15, 3);
        contents.push(12);
        contents.extend_from_slice(&1i32.to_be_bytes());
        contents.extend_from_slice(&attachment);
        contents.push(0);

        let mut entry = Vec::new();
        w_struct(&mut entry, 1, &contents);
        entry
    }

    /// The encoded event of an image message, with the encrypted image bytes.
    fn image_message_event(
        sequence_id: &str,
        message_id: &str,
        key_version: &str,
        c_key: &[u8; 32],
    ) -> Result<(String, Vec<u8>)> {
        image_message_event_in(CONV, SENDER_UID, sequence_id, message_id, key_version, c_key)
    }

    fn image_message_event_in(
        conv: &str,
        sender: &str,
        sequence_id: &str,
        message_id: &str,
        key_version: &str,
        c_key: &[u8; 32],
    ) -> Result<(String, Vec<u8>)> {
        let msg_key = derive_message_key(c_key, sender, message_id);
        let att_key = derive_attachment_key(&msg_key, message_id);
        let encrypted_media = encrypt_secret_stream(&png(), &att_key);
        let encrypted_contents = encrypt_with_secretbox(&media_contents(), &msg_key)?;
        let create_b64 = encode_message_create_event(&encrypted_contents, key_version, None, true);
        let create = base64::engine::general_purpose::STANDARD.decode(&create_b64)?;

        let mut detail = Vec::new();
        w_struct(&mut detail, 1, &create);
        let mut ev = Vec::new();
        w_str(&mut ev, 1, sequence_id);
        w_str(&mut ev, 2, message_id);
        w_str(&mut ev, 3, sender);
        w_str(&mut ev, 4, conv);
        w_str(&mut ev, 6, "1763600000000");
        w_struct(&mut ev, 7, &detail);
        Ok((
            base64::engine::general_purpose::STANDARD.encode(ev),
            encrypted_media,
        ))
    }

    fn wrap_conversation_key(c_key: &[u8; 32], bot_pub: &p256::PublicKey) -> Vec<u8> {
        use aes_gcm::aead::consts::U16;
        use aes_gcm::aead::{Aead, KeyInit};
        use aes_gcm::{AesGcm, Nonce};
        use p256::ecdh::diffie_hellman;
        use sha2::{Digest, Sha256};

        let eph = p256::SecretKey::random(&mut rand::rngs::OsRng);
        let eph_pub = eph.public_key().to_sec1_bytes();
        let shared = diffie_hellman(eph.to_nonzero_scalar(), bot_pub.as_affine());
        let mut h = Sha256::new();
        h.update(shared.raw_secret_bytes());
        h.update([0u8, 0, 0, 1]);
        h.update(&eph_pub);
        let derived = h.finalize();
        let cipher =
            AesGcm::<aes_gcm::aes::Aes128, U16>::new_from_slice(&derived[0..16]).expect("aes key");
        let nonce = Nonce::from_slice(&derived[16..32]);
        let ct = cipher.encrypt(nonce, c_key.as_ref()).expect("encrypt");
        let mut out = eph_pub.to_vec();
        out.extend_from_slice(&ct);
        out
    }

    fn key_change_event(
        sequence_id: &str,
        version: &str,
        c_key: &[u8; 32],
        bot_pub: &p256::PublicKey,
    ) -> String {
        key_change_event_in(CONV, sequence_id, version, c_key, bot_pub)
    }

    fn key_change_event_in(
        conv: &str,
        sequence_id: &str,
        version: &str,
        c_key: &[u8; 32],
        bot_pub: &p256::PublicKey,
    ) -> String {
        let wrapped = base64::engine::general_purpose::STANDARD
            .encode(wrap_conversation_key(c_key, bot_pub));
        let mut entry = Vec::new();
        w_str(&mut entry, 1, SELF_UID);
        w_str(&mut entry, 2, &wrapped);
        entry.push(0);

        let mut kc = Vec::new();
        w_str(&mut kc, 1, version);
        field_header(&mut kc, 15, 2);
        kc.push(12);
        kc.extend_from_slice(&1i32.to_be_bytes());
        kc.extend_from_slice(&entry);
        kc.push(0);

        let mut payload = Vec::new();
        w_struct(&mut payload, 3, &kc);
        let mut ev = Vec::new();
        w_str(&mut ev, 1, sequence_id);
        w_str(&mut ev, 2, "key-change");
        w_str(&mut ev, 3, SENDER_UID);
        w_str(&mut ev, 4, conv);
        w_str(&mut ev, 6, "1763600000000");
        w_struct(&mut ev, 7, &payload);
        base64::engine::general_purpose::STANDARD.encode(ev)
    }

    fn page(encoded_events: Vec<String>, key_changes: Vec<String>, latest: Vec<String>) -> Value {
        page_in(CONV, encoded_events, key_changes, latest)
    }

    /// A page of one conversation; only ids starting with `g` count as groups.
    fn page_in(
        conv: &str,
        encoded_events: Vec<String>,
        key_changes: Vec<String>,
        latest: Vec<String>,
    ) -> Value {
        json!({
            "data": { "get_initial_chat_page": {
                "max_user_sequence_id": "2000",
                "encoded_message_events": encoded_events,
                "items": [{
                    "conversation_detail": {
                        "__typename": if conv.starts_with('g') { "XChatGroupConversationDetail" } else { "XChatConversationDetail" },
                        "conversation_id": conv,
                        "group_metadata": { "group_invite_details": { "group_name": "repro" } },
                        "participants_results": [
                            { "rest_id": SELF_UID, "result": { "rest_id": SELF_UID, "core": { "screen_name": "tietie_x", "name": "Bot" } } },
                            { "rest_id": SENDER_UID, "result": { "rest_id": SENDER_UID, "core": { "screen_name": "someone", "name": "Someone" } } }
                        ]
                    },
                    "latest_conversation_key_change_events": key_changes,
                    "latest_message_events": latest
                }]
            }}
        })
    }

    /// Poll the pages in order after the initial page and collect the messages
    /// the client emits.
    /// `make_pages` receives the bot's identity public key, which the key
    /// change events of a page are wrapped for.
    async fn run<F>(make_pages: F, encrypted_media: Vec<u8>) -> Result<Vec<GenericMessage>>
    where
        F: FnOnce(p256::PublicKey) -> Vec<Value>,
    {
        run_in(CONV, make_pages, encrypted_media).await
    }

    async fn run_in<F>(
        conv: &str,
        make_pages: F,
        encrypted_media: Vec<u8>,
    ) -> Result<Vec<GenericMessage>>
    where
        F: FnOnce(p256::PublicKey) -> Vec<Value>,
    {
        let calls = Arc::new(Mutex::new(0usize));
        let calls_c = Arc::clone(&calls);
        let media_c = encrypted_media.clone();
        let bot_sk = p256::SecretKey::random(&mut rand::rngs::OsRng);
        let pages = make_pages(bot_sk.public_key());
        let page_count = pages.len();
        let served_pages = Arc::new(pages);
        let served_pages_c = Arc::clone(&served_pages);

        let mock = axum::Router::new()
            .route(
                "/graphql/YAfk8zGqRyZoqxfpotxgLA/GetInitialXChatPageQuery",
                axum::routing::get(move || {
                    let calls = Arc::clone(&calls_c);
                    let pages = Arc::clone(&served_pages_c);
                    async move {
                        let mut idx = calls.lock().await;
                        let page = pages
                            .get(*idx)
                            .cloned()
                            .unwrap_or_else(|| pages[0].clone());
                        *idx += 1;
                        axum::Json(page)
                    }
                }),
            )
            .route(
                "/dl/{conv}/{hash}",
                axum::routing::get(move || {
                    let media = media_c.clone();
                    async move { media }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, mock).await;
        });

        let mut conv_keys = std::collections::HashMap::new();
        conv_keys.insert(
            conv.to_string(),
            TwitterConversationKey {
                key: hex::encode([0x55u8; 32]),
                version: "1".to_string(),
            },
        );
        let cfg = TwitterConfig {
            username: "tietie_x".to_string(),
            auth_token: "auth-tok".to_string(),
            ct0: "ct0".to_string(),
            public_key_version: "1".to_string(),
            identity_private_key: hex::encode(bot_sk.to_bytes()),
            conversation_keys: conv_keys,
            poll_interval_ms: Some(600_000),
            ..Default::default()
        };

        let dir = tempdir()?;
        let client = TwitterGroupClient::with_endpoints(
            cfg,
            "Bot".to_string(),
            "https://bot.test".to_string(),
            dir.path().to_path_buf(),
            format!("http://127.0.0.1:{port}/graphql"),
            format!("http://127.0.0.1:{port}/ton"),
            format!("http://127.0.0.1:{port}/dl"),
        );

        let (tx, mut rx) = mpsc::unbounded_channel();
        client.start(tx.clone()).await?;
        // `start` consumes the first page; every later page is one poll.
        for _ in 1..page_count {
            client.poll_once(&tx).await?;
        }

        let mut messages = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let ClientEvent::Message(m) = ev {
                messages.push(m);
            }
        }
        client.stop().await?;
        srv.abort();
        Ok(messages)
    }

    #[tokio::test]
    async fn message_under_rotated_key_in_the_same_page_is_bridged() -> Result<()> {
        let c_key_v2 = [0x66u8; 32];
        let (event, media) = image_message_event("1001", "msg-rotated", "2", &c_key_v2)?;

        let messages = run(
            |bot_pub| {
                let key_change = key_change_event("1002", "2", &c_key_v2, &bot_pub);
                vec![
                    page(vec![], vec![], vec![]),
                    page(vec![event.clone()], vec![key_change], vec![]),
                ]
            },
            media,
        )
        .await?;

        assert_eq!(messages.len(), 1, "expected exactly one bridged message");
        let media = messages[0].media.as_ref().expect("image attached");
        assert_eq!(media.mime_type, "image/png");
        Ok(())
    }

    #[tokio::test]
    async fn message_is_retried_when_its_key_arrives_later() -> Result<()> {
        let c_key_v2 = [0x66u8; 32];
        let (event, media) = image_message_event("1001", "msg-late-key", "2", &c_key_v2)?;

        let messages = run(
            |bot_pub| {
                let key_change = key_change_event("1002", "2", &c_key_v2, &bot_pub);
                vec![
                    page(vec![], vec![], vec![]),
                    page(vec![event.clone()], vec![], vec![]),
                    page(vec![], vec![key_change], vec![]),
                ]
            },
            media,
        )
        .await?;

        assert_eq!(messages.len(), 1, "expected the message once the key arrived");
        assert!(messages[0].media.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn event_delivered_twice_is_bridged_once() -> Result<()> {
        let (event, media) = image_message_event("1001", "msg-dup", "1", &[0x55u8; 32])?;

        let messages = run(
            |_| {
                vec![
                    page(vec![], vec![], vec![]),
                    page(vec![event.clone()], vec![], vec![event.clone()]),
                ]
            },
            media,
        )
        .await?;

        assert_eq!(messages.len(), 1, "the same event must not be bridged twice");
        Ok(())
    }

    #[tokio::test]
    async fn event_that_stays_undecryptable_is_given_up() -> Result<()> {
        let c_key_v2 = [0x66u8; 32];
        let (event, media) = image_message_event("1001", "msg-never", "2", &c_key_v2)?;

        let messages = run(
            |bot_pub| {
                let key_change = key_change_event("1002", "2", &c_key_v2, &bot_pub);
                let mut pages = vec![page(vec![], vec![], vec![])];
                // More polls than the retry limit, so the event runs out of retries.
                for _ in 0..16 {
                    pages.push(page(vec![event.clone()], vec![], vec![]));
                }
                // The key arrives only after the event was given up: a queued
                // event would be bridged here, a given up one must not.
                pages.push(page(vec![], vec![key_change], vec![]));
                pages
            },
            media,
        )
        .await?;

        assert!(
            messages.is_empty(),
            "an event that ran out of retries must not be bridged later"
        );
        Ok(())
    }

    #[tokio::test]
    async fn pending_queue_is_bounded() -> Result<()> {
        let c_key_v2 = [0x66u8; 32];
        let mut events = Vec::new();
        let mut media = Vec::new();
        for i in 0..300 {
            let (event, encrypted) = image_message_event(
                &format!("{}", 2000 + i),
                &format!("msg-{i}"),
                "2",
                &c_key_v2,
            )?;
            events.push(event);
            if i == 0 {
                media = encrypted;
            }
        }

        let messages = run(
            |bot_pub| {
                let key_change = key_change_event("9000", "2", &c_key_v2, &bot_pub);
                vec![
                    page(vec![], vec![], vec![]),
                    page(events.clone(), vec![], vec![]),
                    page(vec![], vec![key_change], vec![]),
                ]
            },
            media,
        )
        .await?;

        // MAX_PENDING_EVENTS in the client: the rest wait for a later page.
        assert_eq!(
            messages.len(),
            256,
            "only the events that fit the pending queue can be retried"
        );
        Ok(())
    }

    #[tokio::test]
    async fn own_message_is_neither_bridged_nor_retried() -> Result<()> {
        let c_key_v2 = [0x66u8; 32];
        let (event, media) =
            image_message_event_in(CONV, SELF_UID, "1001", "msg-self", "2", &c_key_v2)?;

        let messages = run(
            |bot_pub| {
                let key_change = key_change_event("1002", "2", &c_key_v2, &bot_pub);
                vec![
                    page(vec![], vec![], vec![]),
                    page(vec![event.clone()], vec![], vec![]),
                    page(vec![], vec![key_change], vec![]),
                ]
            },
            media,
        )
        .await?;

        assert!(
            messages.is_empty(),
            "the bot's own message must not be bridged back, even once its key arrives"
        );
        Ok(())
    }

    /// An edit event of its own, targeting `target_message_id`.
    fn edit_event(sequence_id: &str, event_message_id: &str, target_message_id: &str, c_key: &[u8; 32]) -> Result<String> {
        let plaintext = encode_edit_contents(&XChatEditContents {
            target_sequence_id: None,
            target_message_id: Some(target_message_id.to_string()),
            updated_text: "edited".to_string(),
        });
        let msg_key = derive_message_key(c_key, SENDER_UID, event_message_id);
        let encrypted = encrypt_with_secretbox(&plaintext, &msg_key)?;
        let create_b64 = encode_message_create_event(&encrypted, "1", None, false);
        let create = base64::engine::general_purpose::STANDARD.decode(&create_b64)?;
        let mut detail = Vec::new();
        w_struct(&mut detail, 1, &create);
        let mut ev = Vec::new();
        w_str(&mut ev, 1, sequence_id);
        w_str(&mut ev, 2, event_message_id);
        w_str(&mut ev, 3, SENDER_UID);
        w_str(&mut ev, 4, CONV);
        w_str(&mut ev, 6, "1763600000000");
        w_struct(&mut ev, 7, &detail);
        Ok(base64::engine::general_purpose::STANDARD.encode(ev))
    }

    #[tokio::test]
    async fn per_message_state_is_bounded() -> Result<()> {
        let c_key = [0x55u8; 32];
        let (first_event, media) = image_message_event("1001", "msg-oldest", "1", &c_key)?;
        let (last_event, _) = image_message_event("9002", "msg-newest", "1", &c_key)?;
        let edit_old = edit_event("9003", "edit-old", "msg-oldest", &c_key)?;
        let edit_new = edit_event("9004", "edit-new", "msg-newest", &c_key)?;
        // Filler messages between the two, enough to push the oldest out of the
        // bounded per-message state.
        let filler: Vec<String> = (0..5000)
            .map(|i| {
                image_message_event(&format!("{}", 10_000 + i), &format!("filler-{i}"), "1", &c_key)
                    .map(|(ev, _)| ev)
            })
            .collect::<Result<Vec<_>>>()?;

        let calls = Arc::new(Mutex::new(0usize));
        let calls_c = Arc::clone(&calls);
        let media_c = media.clone();
        let bot_sk = p256::SecretKey::random(&mut rand::rngs::OsRng);
        let pages = Arc::new(vec![
            page(vec![], vec![], vec![]),
            page(vec![first_event], vec![], vec![]),
            page(filler, vec![], vec![]),
            page(vec![last_event], vec![], vec![]),
            page(vec![edit_old], vec![], vec![]),
            page(vec![edit_new], vec![], vec![]),
        ]);
        let pages_c = Arc::clone(&pages);
        let mock = axum::Router::new()
            .route(
                "/graphql/YAfk8zGqRyZoqxfpotxgLA/GetInitialXChatPageQuery",
                axum::routing::get(move || {
                    let calls = Arc::clone(&calls_c);
                    let pages = Arc::clone(&pages_c);
                    async move {
                        let mut idx = calls.lock().await;
                        let page = pages.get(*idx).cloned().unwrap_or_else(|| pages[0].clone());
                        *idx += 1;
                        axum::Json(page)
                    }
                }),
            )
            .route(
                "/dl/{conv}/{hash}",
                axum::routing::get(move || {
                    let media = media_c.clone();
                    async move { media }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, mock).await;
        });
        let mut conv_keys = std::collections::HashMap::new();
        conv_keys.insert(
            CONV.to_string(),
            TwitterConversationKey {
                key: hex::encode(c_key),
                version: "1".to_string(),
            },
        );
        let cfg = TwitterConfig {
            username: "tietie_x".to_string(),
            auth_token: "auth-tok".to_string(),
            ct0: "ct0".to_string(),
            public_key_version: "1".to_string(),
            identity_private_key: hex::encode(bot_sk.to_bytes()),
            conversation_keys: conv_keys,
            poll_interval_ms: Some(600_000),
            ..Default::default()
        };
        let dir = tempdir()?;
        let client = TwitterGroupClient::with_endpoints(
            cfg,
            "Bot".to_string(),
            "https://bot.test".to_string(),
            dir.path().to_path_buf(),
            format!("http://127.0.0.1:{port}/graphql"),
            format!("http://127.0.0.1:{port}/ton"),
            format!("http://127.0.0.1:{port}/dl"),
        );
        let (tx, mut rx) = mpsc::unbounded_channel();
        client.start(tx.clone()).await?;
        for _ in 1..pages.len() {
            client.poll_once(&tx).await?;
        }
        let mut edits = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let ClientEvent::EditMessage(m) = ev {
                edits.push(m.message_id);
            }
        }
        client.stop().await?;
        srv.abort();
        assert_eq!(edits, vec!["msg-newest".to_string()], "only the recent message keeps edit context");
        Ok(())
    }

    #[tokio::test]
    async fn event_outside_the_bridged_scope_is_not_retried() -> Result<()> {
        let c_key_v2 = [0x66u8; 32];
        let conv = "dm-1";
        let (event, media) =
            image_message_event_in(conv, SENDER_UID, "1001", "msg-dm", "2", &c_key_v2)?;

        let messages = run_in(
            conv,
            |bot_pub| {
                let key_change = key_change_event_in(conv, "1002", "2", &c_key_v2, &bot_pub);
                vec![
                    page_in(conv, vec![], vec![], vec![]),
                    page_in(conv, vec![event.clone()], vec![], vec![]),
                    page_in(conv, vec![], vec![key_change], vec![]),
                ]
            },
            media,
        )
        .await?;

        assert!(
            messages.is_empty(),
            "a conversation outside the bridged scope must not be bridged, even once its key arrives"
        );
        Ok(())
    }
}

#[tokio::test]
async fn matrix_stickers_webm_and_image_convert_and_send_as_telegram_stickers() -> Result<()> {
    use axum::body::Bytes;
    use axum::http::HeaderMap;
    use tietie_bot::clients::matrix::MatrixUserBotClient;
    use tietie_bot::clients::telegram::TelegramBotClient;
    use tietie_bot::clients::{GenericClient, MediaType, MessageToSend};
    use tietie_bot::utils::ffmpeg::{
        probe_ffmpeg, sniff_media_mime, TELEGRAM_STATIC_STICKER_MAX_BYTES,
        TELEGRAM_VIDEO_STICKER_MAX_BYTES,
    };

    let Some(ffmpeg) = probe_ffmpeg("ffmpeg").await else {
        eprintln!("skipping sticker conversion test because ffmpeg is unavailable");
        return Ok(());
    };
    assert!(
        ffmpeg.has_libvpx_vp9_encoder && ffmpeg.has_libwebp_encoder,
        "ffmpeg must support libvpx-vp9 and libwebp encoders"
    );

    let dir = tempfile::tempdir()?;
    // 1. Generate a 200x100 4-second WebM with audio track (violates size, duration, audio, dimensions)
    let src_webm_path = dir.path().join("src.webm");
    let webm_gen = tokio::process::Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "color=c=blue@0.5:s=200x100:d=4,format=rgba",
            "-f",
            "lavfi",
            "-i",
            "anullsrc=r=44100:cl=mono",
            "-t",
            "4",
            "-c:v",
            "libvpx-vp9",
            "-pix_fmt",
            "yuva420p",
            "-auto-alt-ref",
            "0",
            "-c:a",
            "libopus",
            "-f",
            "webm",
        ])
        .arg(&src_webm_path)
        .output()
        .await?;
    assert!(
        webm_gen.status.success(),
        "failed to generate sample webm: {}",
        String::from_utf8_lossy(&webm_gen.stderr)
    );
    let src_webm = std::fs::read(&src_webm_path)?;

    // 2. Generate a 200x100 RGBA PNG sticker
    let src_png_path = dir.path().join("src.png");
    let png_gen = tokio::process::Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "color=c=red@0.5:s=200x100:d=1,format=rgba",
            "-frames:v",
            "1",
            "-f",
            "image2",
        ])
        .arg(&src_png_path)
        .output()
        .await?;
    assert!(
        png_gen.status.success(),
        "failed to generate sample png: {}",
        String::from_utf8_lossy(&png_gen.stderr)
    );
    let src_png = std::fs::read(&src_png_path)?;

    // 3. Mock Matrix homeserver serving profile & mxc media downloads
    let webm_for_mx = src_webm.clone();
    let png_for_mx = src_png.clone();
    let png_for_http = src_png.clone();
    let mx_app = axum::Router::new()
        .route(
            "/_matrix/client/v3/profile/{user_id}",
            axum::routing::get(|| async { axum::Json(json!({ "displayname": "Alice" })) }),
        )
        .route(
            "/_matrix/client/v1/media/download/{server}/{media_id}",
            axum::routing::get(
                move |axum::extract::Path((_srv, media_id)): axum::extract::Path<(String, String)>| {
                    let webm = webm_for_mx.clone();
                    let png = png_for_mx.clone();
                    async move {
                        if media_id == "webm1" {
                            (
                                [(axum::http::header::CONTENT_TYPE, "video/webm")],
                                webm,
                            )
                        } else {
                            (
                                [(axum::http::header::CONTENT_TYPE, "image/png")],
                                png,
                            )
                        }
                    }
                },
            ),
        )
        .route(
            "/mxc/matrix.example/png_url_only",
            axum::routing::get(move || {
                let png = png_for_http.clone();
                async move { ([(axum::http::header::CONTENT_TYPE, "image/png")], png) }
            }),
        );
    let mx_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let mx_port = mx_listener.local_addr()?.port();
    let mx_srv = tokio::spawn(async move {
        let _ = axum::serve(mx_listener, mx_app).await;
    });

    // 4. Mock Telegram Bot API recording all requests (JSON + multipart)
    #[derive(Clone, Debug)]
    struct RecordedTgCall {
        token: String,
        method: String,
        content_type: String,
        body: Vec<u8>,
    }
    let tg_calls: Arc<Mutex<Vec<RecordedTgCall>>> = Arc::new(Mutex::new(Vec::new()));
    let tg_calls_c = Arc::clone(&tg_calls);
    let msg_seq = Arc::new(std::sync::atomic::AtomicI64::new(100));
    let tg_app = axum::Router::new().route(
        "/{bot_token}/{method}",
        axum::routing::post(
            move |axum::extract::Path((bot_token, method)): axum::extract::Path<(String, String)>,
                  headers: HeaderMap,
                  body: Bytes| {
                let calls = Arc::clone(&tg_calls_c);
                let seq = Arc::clone(&msg_seq);
                async move {
                    let ct = headers
                        .get(axum::http::header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    calls.lock().await.push(RecordedTgCall {
                        token: bot_token.trim_start_matches("bot").to_string(),
                        method: method.clone(),
                        content_type: ct,
                        body: body.to_vec(),
                    });
                    if method == "getChat" {
                        return axum::Json(json!({ "ok": true, "result": { "id": -1001, "type": "supergroup" } }));
                    }
                    let id = seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    axum::Json(json!({
                        "ok": true,
                        "result": {
                            "message_id": id,
                            "chat": { "id": -1001, "type": "supergroup" },
                            "date": 1700000000,
                            "text": ""
                        }
                    }))
                }
            },
        ),
    );
    let tg_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let tg_port = tg_listener.local_addr()?.port();
    let tg_srv = tokio::spawn(async move {
        let _ = axum::serve(tg_listener, tg_app).await;
    });

    // Helper to extract the uploaded binary file part from a multipart/form-data body.
    fn extract_multipart_file(body: &[u8], expected_filename: &str, expected_mime: &str) -> Vec<u8> {
        let needle_hdr = format!("name=\"sticker\"; filename=\"{expected_filename}\"");
        let body_lossy = String::from_utf8_lossy(body);
        assert!(
            body_lossy.contains(&needle_hdr),
            "multipart missing expected disposition `{needle_hdr}`"
        );
        let mime_needle = format!("content-type: {expected_mime}");
        assert!(
            body_lossy.to_ascii_lowercase().contains(&mime_needle),
            "multipart missing expected content-type `{expected_mime}`"
        );
        // Locate the file header and skip past `\r\n\r\n` to the raw payload, stopping at `\r\n--`
        let hdr_pos = body
            .windows(needle_hdr.len())
            .position(|w| w == needle_hdr.as_bytes())
            .expect("disposition bytes");
        let after_hdr = &body[hdr_pos..];
        let payload_rel = after_hdr
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("multipart header terminator")
            + 4;
        let payload_start = &after_hdr[payload_rel..];
        let payload_end = payload_start
            .windows(4)
            .position(|w| w == b"\r\n--")
            .expect("multipart boundary end");
        payload_start[..payload_end].to_vec()
    }

    let db = Database::open(dir.path().join("stickers.db"))?;
    db.init_all().await?;

    let mx = MatrixUserBotClient::new(
        format!("http://127.0.0.1:{mx_port}"),
        "mx-token".to_string(),
        format!("http://127.0.0.1:{mx_port}"),
        dir.path().join("mx-storage.json"),
    );
    let tg = TelegramBotClient::with_api_root(
        "10000:HOST_TOKEN".to_string(),
        format!("http://127.0.0.1:{tg_port}"),
        format!("http://127.0.0.1:{mx_port}"),
        db.clone(),
    );

    // 5. Matrix incoming WebM m.sticker -> MediaType::Sticker -> Telegram sendSticker (sticker.webm)
    let webm_event = json!({
        "type": "m.sticker",
        "event_id": "$ev_webm",
        "sender": "@alice:matrix.example",
        "origin_server_ts": 1700000001000i64,
        "content": {
            "body": "cat.webm",
            "url": "mxc://matrix.example/webm1",
            "info": {
                "mimetype": "video/webm",
                "size": src_webm.len(),
                "w": 200,
                "h": 100
            }
        }
    });
    let gm_webm = mx
        .transform_event("!room:matrix.example", &webm_event)
        .await
        .expect("transform webm m.sticker");
    assert_eq!(gm_webm.text, "");
    assert_eq!(gm_webm.media_bridging_prefix.as_deref(), Some("[🖼️ 贴纸] "));
    let webm_media = gm_webm.media.clone().expect("webm sticker media");
    assert_eq!(webm_media.media_type, MediaType::Sticker);
    assert_eq!(webm_media.mime_type, "video/webm");
    assert!(webm_media.raw_data.is_some());

    tg.send_message(MessageToSend {
        client_name: "telegram".to_string(),
        chat_id: "-1001".to_string(),
        text: gm_webm.text.clone(),
        media_bridging_prefix: gm_webm.media_bridging_prefix.clone(),
        media: Some(webm_media),
        bridged_message: Some(Box::new(gm_webm.clone())),
        ..Default::default()
    })
    .await?;

    {
        let calls = tg_calls.lock().await;
        assert_eq!(calls.len(), 2, "host bot should sendSticker + sender label sendMessage");
        assert_eq!(calls[0].method, "sendSticker");
        assert!(calls[0].content_type.starts_with("multipart/form-data"));
        let uploaded_webm = extract_multipart_file(&calls[0].body, "sticker.webm", "video/webm");
        assert_eq!(sniff_media_mime(&uploaded_webm), Some("video/webm"));
        assert!(
            uploaded_webm.len() <= TELEGRAM_VIDEO_STICKER_MAX_BYTES,
            "converted webm sticker must be <= 256 KB, got {}",
            uploaded_webm.len()
        );
        // Verify with ffprobe: VP9, 512x256, no audio stream, duration <= 3.05s
        let out_webm_path = dir.path().join("uploaded.webm");
        std::fs::write(&out_webm_path, &uploaded_webm)?;
        let probe = tokio::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type,codec_name,width,height",
                "-show_entries",
                "format=duration",
                "-of",
                "json",
            ])
            .arg(&out_webm_path)
            .output()
            .await?;
        assert!(probe.status.success());
        let probe_json: serde_json::Value = serde_json::from_slice(&probe.stdout)?;
        let streams = probe_json["streams"].as_array().expect("streams");
        assert_eq!(streams.len(), 1, "video sticker must have no audio stream");
        assert_eq!(streams[0]["codec_type"], "video");
        assert_eq!(streams[0]["codec_name"], "vp9");
        assert_eq!(streams[0]["width"], 512);
        assert_eq!(streams[0]["height"], 256);
        let dur: f64 = probe_json["format"]["duration"]
            .as_str()
            .unwrap_or("99")
            .parse()
            .unwrap_or(99.0);
        assert!(dur <= 3.05, "video sticker duration must be <= 3s, got {dur}");

        assert_eq!(calls[1].method, "sendMessage");
        let second_json: serde_json::Value = serde_json::from_slice(&calls[1].body)?;
        assert!(second_json["text"].as_str().unwrap_or("").contains("Alice: [🖼️ 贴纸]"));
    }

    // 6. Matrix incoming PNG m.sticker -> MediaType::Sticker -> Telegram sendSticker (sticker.webp)
    tg_calls.lock().await.clear();
    let png_event = json!({
        "type": "m.sticker",
        "event_id": "$ev_png",
        "sender": "@alice:matrix.example",
        "origin_server_ts": 1700000002000i64,
        "content": {
            "body": "smile.png",
            "url": "mxc://matrix.example/png1",
            "info": {
                "mimetype": "image/png",
                "size": src_png.len(),
                "w": 200,
                "h": 100
            }
        }
    });
    let gm_png = mx
        .transform_event("!room:matrix.example", &png_event)
        .await
        .expect("transform png m.sticker");
    assert_eq!(gm_png.text, "");
    let png_media = gm_png.media.clone().expect("png sticker media");
    assert_eq!(png_media.media_type, MediaType::Sticker);
    assert_eq!(png_media.mime_type, "image/png");

    tg.send_message(MessageToSend {
        client_name: "telegram".to_string(),
        chat_id: "-1001".to_string(),
        text: gm_png.text.clone(),
        media_bridging_prefix: gm_png.media_bridging_prefix.clone(),
        media: Some(png_media),
        bridged_message: Some(Box::new(gm_png.clone())),
        ..Default::default()
    })
    .await?;

    {
        let calls = tg_calls.lock().await;
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].method, "sendSticker");
        assert!(calls[0].content_type.starts_with("multipart/form-data"));
        let uploaded_webp = extract_multipart_file(&calls[0].body, "sticker.webp", "image/webp");
        assert_eq!(sniff_media_mime(&uploaded_webp), Some("image/webp"));
        assert!(uploaded_webp.len() <= TELEGRAM_STATIC_STICKER_MAX_BYTES);
        let dim = imagesize::blob_size(&uploaded_webp)?;
        assert_eq!((dim.width, dim.height), (512, 256));
    }

    // 7. Puppet bot sends URL-only image sticker -> downloads, converts to 512x256 WEBP,
    //    uploads via puppet token sendSticker, and does NOT emit extra text sendMessage.
    tg_calls.lock().await.clear();
    db.set_puppet(
        "matrix",
        "@alice:matrix.example",
        "telegram",
        "20000:PUPPET_TOKEN",
    )
    .await?;
    let mut url_only_media = gm_png.media.clone().unwrap();
    url_only_media.raw_data = None;
    url_only_media.url = format!("http://127.0.0.1:{mx_port}/mxc/matrix.example/png_url_only");

    tg.send_message(MessageToSend {
        client_name: "telegram".to_string(),
        chat_id: "-1001".to_string(),
        text: String::new(),
        media_bridging_prefix: Some("[🖼️ 贴纸] ".to_string()),
        media: Some(url_only_media),
        bridged_message: Some(Box::new(gm_png)),
        ..Default::default()
    })
    .await?;

    {
        let calls = tg_calls.lock().await;
        let send_calls: Vec<_> = calls.iter().filter(|c| c.method != "getChat").collect();
        assert_eq!(
            send_calls.len(),
            1,
            "puppet bot should send only sendSticker without extra text message"
        );
        assert_eq!(send_calls[0].token, "20000:PUPPET_TOKEN");
        assert_eq!(send_calls[0].method, "sendSticker");
        let uploaded_webp =
            extract_multipart_file(&send_calls[0].body, "sticker.webp", "image/webp");
        let dim = imagesize::blob_size(&uploaded_webp)?;
        assert_eq!((dim.width, dim.height), (512, 256));
    }

    mx_srv.abort();
    tg_srv.abort();
    Ok(())
}

#[tokio::test]
async fn telegram_attachment_preserves_filename_and_mime_in_matrix() -> Result<()> {
    use axum::http::{HeaderMap, Uri};
    use tietie_bot::clients::matrix::federation::MatrixFederationServer;
    use tietie_bot::clients::matrix::MatrixUserBotClient;
    use tietie_bot::clients::telegram::TelegramBotClient;
    use tietie_bot::clients::{GenericClient, MessageToSend};
    use tietie_bot::config::MatrixFederationConfig;
    use tietie_bot::server::{build_router, ServerState};

    let dir = tempfile::tempdir()?;
    let db = Database::open(dir.path().join("att.db"))?;
    db.init_all().await?;

    // 1. Mock Telegram API + file server returning application/octet-stream (like real Telegram CDN)
    let tg_app = axum::Router::new()
        .route(
            "/botTOKEN/getFile",
            axum::routing::post(|axum::Json(payload): axum::Json<Value>| async move {
                let fid = payload["file_id"].as_str().unwrap_or("unknown");
                axum::Json(json!({
                    "ok": true,
                    "result": {
                        "file_id": fid,
                        "file_path": format!("documents/{fid}")
                    }
                }))
            }),
        )
        .route(
            "/file/botTOKEN/documents/{fid}",
            axum::routing::get(|| async {
                (
                    [(
                        axum::http::header::CONTENT_TYPE,
                        "application/octet-stream",
                    )],
                    b"%PDF-1.7 mock pdf content".to_vec(),
                )
            }),
        );
    let tg_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let tg_port = tg_listener.local_addr()?.port();
    let tg_srv = tokio::spawn(async move {
        let _ = axum::serve(tg_listener, tg_app).await;
    });

    // 2. Real tietie-bot HTTP router exposing /f/{file}
    let app_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let app_port = app_listener.local_addr()?.port();
    let server_root = format!("http://127.0.0.1:{app_port}");

    let tg = TelegramBotClient::with_api_root(
        "TOKEN".to_string(),
        format!("http://127.0.0.1:{tg_port}"),
        server_root.clone(),
        db.clone(),
    );

    let router = build_router(ServerState {
        config: Arc::new(AppConfig::default()),
        db: db.clone(),
        telegram: Some(Arc::clone(&tg)),
        matrix: None,
        matrix_federation: None,
        http: reqwest::Client::new(),
        log_sink: None,
        update_options: None,
        clients: None,
        xchat_cache_dir: dir.path().join("xmedia"),
    });
    let app_srv = tokio::spawn(async move {
        let _ = axum::serve(app_listener, router).await;
    });

    // 3. Parse Telegram document messages (octet-stream with .pdf name, missing mime with .apk name, audio .flac)
    let pdf_msg = tg
        .transform_message(&json!({
            "message_id": 10,
            "date": 1700000000,
            "chat": { "id": -1001, "type": "supergroup" },
            "from": { "id": 42, "first_name": "Alice" },
            "document": {
                "file_id": "FILE_PDF_1",
                "file_unique_id": "uniq_pdf_1",
                "file_name": "报告_v2.pdf",
                "mime_type": "application/octet-stream",
                "file_size": 25
            }
        }))
        .await;
    let pdf_media = pdf_msg.media.clone().expect("pdf media");
    assert_eq!(pdf_media.filename.as_deref(), Some("报告_v2.pdf"));
    assert_eq!(pdf_media.mime_type, "application/pdf");
    assert!(
        pdf_media.url.ends_with("/f/uniq_pdf_1.pdf"),
        "expected .pdf extension in URL, got {}",
        pdf_media.url
    );

    let apk_msg = tg
        .transform_message(&json!({
            "message_id": 11,
            "date": 1700000001,
            "chat": { "id": -1001, "type": "supergroup" },
            "from": { "id": 42, "first_name": "Alice" },
            "document": {
                "file_id": "FILE_APK_1",
                "file_unique_id": "uniq_apk_1",
                "file_name": "app-release.apk",
                "file_size": 1024
            }
        }))
        .await;
    let apk_media = apk_msg.media.clone().expect("apk media");
    assert_eq!(apk_media.filename.as_deref(), Some("app-release.apk"));
    assert_eq!(
        apk_media.mime_type,
        "application/vnd.android.package-archive"
    );
    assert!(apk_media.url.ends_with("/f/uniq_apk_1.apk"));

    let audio_msg = tg
        .transform_message(&json!({
            "message_id": 12,
            "date": 1700000002,
            "chat": { "id": -1001, "type": "supergroup" },
            "from": { "id": 42, "first_name": "Alice" },
            "audio": {
                "file_id": "FILE_FLAC_1",
                "file_unique_id": "uniq_flac_1",
                "file_name": "demo.flac",
                "mime_type": "audio/flac",
                "file_size": 2048
            }
        }))
        .await;
    let audio_media = audio_msg.media.clone().expect("audio media");
    assert_eq!(audio_media.filename.as_deref(), Some("demo.flac"));
    assert_eq!(audio_media.mime_type, "audio/flac");
    assert!(audio_media.url.ends_with("/f/uniq_flac_1.flac"));

    // 4. Verify /f/ proxy route serves accurate Content-Type instead of application/octet-stream
    let http = reqwest::Client::new();
    let proxied_pdf = http.get(&pdf_media.url).send().await?;
    assert_eq!(proxied_pdf.status(), 200);
    assert_eq!(
        proxied_pdf
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/pdf")
    );
    let proxied_apk = http.get(&apk_media.url).send().await?;
    assert_eq!(proxied_apk.status(), 200);
    assert_eq!(
        proxied_apk
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/vnd.android.package-archive")
    );

    // 5. Mock Matrix homeserver capturing upload query/Content-Type and sent room events
    let uploads: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let uploads_c = Arc::clone(&uploads);
    let sent_events: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let sent_events_c = Arc::clone(&sent_events);
    let mx_app = axum::Router::new()
        .route(
            "/_matrix/media/v3/upload",
            axum::routing::post(move |uri: Uri, headers: HeaderMap| {
                let ups = Arc::clone(&uploads_c);
                async move {
                    let ct = headers
                        .get(axum::http::header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    ups.lock()
                        .await
                        .push((uri.query().unwrap_or("").to_string(), ct));
                    axum::Json(json!({ "content_uri": "mxc://mx.test/uploaded1" }))
                }
            }),
        )
        .route(
            "/_matrix/client/v3/rooms/{room_id}/send/{ev_type}/{txn}",
            axum::routing::put(
                move |axum::extract::Path((_room, ev_type, _txn)): axum::extract::Path<(
                    String,
                    String,
                    String,
                )>,
                      axum::Json(body): axum::Json<Value>| {
                    let evs = Arc::clone(&sent_events_c);
                    async move {
                        evs.lock().await.push((ev_type, body));
                        axum::Json(json!({ "event_id": "$ev1" }))
                    }
                },
            ),
        );
    let mx_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let mx_port = mx_listener.local_addr()?.port();
    let mx_srv = tokio::spawn(async move {
        let _ = axum::serve(mx_listener, mx_app).await;
    });

    let mx = MatrixUserBotClient::new(
        format!("http://127.0.0.1:{mx_port}"),
        "mx-tok".to_string(),
        server_root.clone(),
        dir.path().join("mx-att-storage.json"),
    );

    // Send PDF and FLAC audio to Matrix via host bot path
    mx.send_message(MessageToSend {
        client_name: "matrix".to_string(),
        chat_id: "!room:mx.test".to_string(),
        text: String::new(),
        media: Some(pdf_media.clone()),
        bridged_message: Some(Box::new(pdf_msg.clone())),
        ..Default::default()
    })
    .await?;

    mx.send_message(MessageToSend {
        client_name: "matrix".to_string(),
        chat_id: "!room:mx.test".to_string(),
        text: String::new(),
        media: Some(audio_media.clone()),
        bridged_message: Some(Box::new(audio_msg)),
        ..Default::default()
    })
    .await?;

    {
        let ups = uploads.lock().await;
        assert_eq!(ups.len(), 2);
        assert!(
            ups[0].0.contains("filename="),
            "expected filename query param on upload, got {:?}",
            ups[0].0
        );
        assert_eq!(ups[0].1, "application/pdf");
        assert!(ups[1].0.contains("filename=demo.flac"));
        assert_eq!(ups[1].1, "audio/flac");

        let evs = sent_events.lock().await;
        let pdf_ev = &evs[0].1;
        assert_eq!(pdf_ev["msgtype"], "m.file");
        assert_eq!(pdf_ev["body"], "报告_v2.pdf");
        assert_eq!(pdf_ev["filename"], "报告_v2.pdf");
        assert_eq!(pdf_ev["info"]["mimetype"], "application/pdf");
        assert_eq!(pdf_ev["info"]["size"], 25);
        assert!(pdf_ev["info"].get("w").is_none());

        let audio_ev = &evs[2].1;
        assert_eq!(audio_ev["msgtype"], "m.audio");
        assert_eq!(audio_ev["body"], "demo.flac");
        assert_eq!(audio_ev["filename"], "demo.flac");
        assert_eq!(audio_ev["info"]["mimetype"], "audio/flac");
    }

    // 6. Verify federation media proxy preserves MIME and Content-Disposition filename even when
    //    the upstream endpoint responds with application/octet-stream
    let fed_cfg = MatrixFederationConfig {
        server_name: "fed.test".to_string(),
        signing_key_path: dir.path().join("fed.key").to_string_lossy().to_string(),
        user_prefix: "_tietie_".to_string(),
        ..Default::default()
    };
    let fed = MatrixFederationServer::new(fed_cfg, db.clone(), reqwest::Client::new()).await?;
    let octet_upstream_url = format!("http://127.0.0.1:{tg_port}/file/botTOKEN/documents/FILE_PDF_1");
    let mxc = fed
        .register_proxied_media_with_filename(
            &octet_upstream_url,
            "application/pdf",
            Some("报告_v2.pdf"),
        )
        .await?;
    let media_id = mxc.rsplit('/').next().unwrap();
    let (_boundary, multipart_body) = fed.serve_federation_media(media_id).await?;
    let body_str = String::from_utf8_lossy(&multipart_body);
    assert!(
        body_str.contains("Content-Type: application/pdf\r\n"),
        "federation media must keep stored MIME when upstream returns octet-stream: {body_str}"
    );
    assert!(
        body_str.contains("filename*=UTF-8''") && body_str.contains(".pdf"),
        "federation media must include Content-Disposition filename: {body_str}"
    );

    mx_srv.abort();
    app_srv.abort();
    tg_srv.abort();
    Ok(())
}

#[tokio::test]
async fn twitter_unencrypted_dm_bridging_send_receive_and_id_normalization() -> Result<()> {
    use base64::Engine as _;
    use tietie_bot::clients::twitter::crypto::{
        decode_edit_contents, decode_plaintext_message_contents, decode_reaction_contents,
        decode_thrift_struct, encode_plaintext_message_contents,
        encode_unencrypted_message_create_event, ThriftValue, ThriftWriter,
    };
    use tietie_bot::clients::twitter::{normalize_xchat_conversation_id, TwitterGroupClient};
    use tietie_bot::clients::{
        ClientEvent, GenericClient, GenericMedia, GenericMessage, GenericMessageReaction,
        MediaType, MessageToEdit, MessageToSend,
    };
    use tietie_bot::config::TwitterConfig;

    assert_eq!(
        normalize_xchat_conversation_id("3184828508-2133942871216816128"),
        "3184828508:2133942871216816128"
    );
    assert_eq!(
        normalize_xchat_conversation_id("g2128923746451026315"),
        "g2128923746451026315"
    );

    let dir = tempfile::tempdir()?;
    let db = Database::open(dir.path().join("tw_unenc.db"))?;
    db.init_all().await?;

    // 1. Register bridge using hyphenated Twitter DM URL ID -> stored & queryable under colon ID
    db.register_bridge("telegram", "-1009", "twitter", "3184828508-2133942871216816128")
        .await?;
    let peers_from_colon = db
        .get_bridged_chats("twitter", "3184828508:2133942871216816128")
        .await?;
    assert_eq!(peers_from_colon.len(), 1);
    assert_eq!(peers_from_colon[0].chat_id, "-1009");
    let peers_from_tg = db.get_bridged_chats("telegram", "-1009").await?;
    assert_eq!(peers_from_tg[0].chat_id, "3184828508:2133942871216816128");

    // Helper to build an unencrypted incoming XChat encoded event (matching real server wire format)
    let build_incoming_unencrypted_event = |seq: &str, mid: &str, sender: &str, conv: &str, text: &str| {
        let pt = encode_plaintext_message_contents(text, &[], None, &[]);
        let mut w = ThriftWriter::new();
        w.write_string_field(1, seq)
            .write_string_field(2, mid)
            .write_string_field(3, sender)
            .write_string_field(4, conv)
            .write_string_field(6, "1797844667061")
            .write_struct_field(7, |p| {
                p.write_struct_field(1, |c| {
                    c.write_binary_field(100, &pt).write_bool_field(102, true);
                });
            })
            .write_stop();
        base64::engine::general_purpose::STANDARD.encode(w.into_bytes())
    };

    let conv_id = "3184828508:2133942871216816128";
    let init_ev = build_incoming_unencrypted_event("100", "init-m1", "3184828508", conv_id, "old");
    let new_ev = build_incoming_unencrypted_event("101", "new-m2", "3184828508", conv_id, "hello unencrypted");

    let poll_idx = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let poll_idx_c = Arc::clone(&poll_idx);
    let sent_mutations: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let sent_mutations_c = Arc::clone(&sent_mutations);
    let seq_counter = Arc::new(std::sync::atomic::AtomicU64::new(200));

    let init_ev_c = init_ev.clone();
    let new_ev_c = new_ev.clone();
    let app = axum::Router::new()
        .route(
            "/YAfk8zGqRyZoqxfpotxgLA/GetInitialXChatPageQuery",
            axum::routing::get(move || {
                let idx = poll_idx_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let ev = if idx == 0 {
                    init_ev_c.clone()
                } else {
                    new_ev_c.clone()
                };
                async move {
                    axum::Json(json!({
                        "data": {
                            "get_initial_chat_page": {
                                "max_user_sequence_id": if idx == 0 { "100" } else { "101" },
                                "message_pull_version": 1,
                                "items": [{
                                    "conversation_detail": {
                                        "__typename": "XChatDirectConversationDetail",
                                        "conversation_id": conv_id,
                                        "participants_results": [
                                            { "rest_id": "2133942871216816128", "result": { "rest_id": "2133942871216816128", "core": { "screen_name": "bot_acc", "name": "Bot" } } },
                                            { "rest_id": "3184828508", "result": { "rest_id": "3184828508", "core": { "screen_name": "astraorsa", "name": "Astra" } } }
                                        ]
                                    },
                                    "latest_conversation_key_change_events": [],
                                    "latest_message_events": [ev]
                                }]
                            }
                        }
                    }))
                }
            }),
        )
        .route(
            "/TWRPP7gnKwV_R8-tE-Dd3Q/SendMessageCreateMutation",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                let muts = Arc::clone(&sent_mutations_c);
                let seq_c = Arc::clone(&seq_counter);
                async move {
                    let vars_str = body["variables"].as_str().unwrap_or("{}");
                    let vars: Value = serde_json::from_str(vars_str).unwrap_or_else(|_| json!({}));
                    let mid = vars["message_id"].as_str().unwrap_or("m").to_string();
                    let cid = vars["conversation_id"].as_str().unwrap_or("").to_string();
                    muts.lock().await.push(vars);
                    let seq = seq_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst).to_string();
                    let mut w = ThriftWriter::new();
                    w.write_string_field(1, &seq)
                        .write_string_field(2, &mid)
                        .write_string_field(3, "2133942871216816128")
                        .write_string_field(4, &cid)
                        .write_string_field(6, "1797844668000")
                        .write_stop();
                    let encoded = base64::engine::general_purpose::STANDARD.encode(w.into_bytes());
                    axum::Json(json!({
                        "data": {
                            "xchat_send_create_message_event": {
                                "encoded_message_event": encoded
                            }
                        }
                    }))
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let cfg = TwitterConfig {
        auth_token: "tok".to_string(),
        ct0: "ct0".to_string(),
        username: "bot_acc".to_string(),
        ..Default::default()
    };
    let tw = TwitterGroupClient::with_endpoints(
        cfg,
        "Bot".to_string(),
        "https://bot.test".to_string(),
        dir.path().join("xmedia"),
        format!("http://127.0.0.1:{port}"),
        format!("http://127.0.0.1:{port}"),
        format!("http://127.0.0.1:{port}"),
    );
    tw.attach_database(db.clone());

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    tw.initialize_session(Some(&tx)).await?;

    // 2. Poll receives unencrypted 1:1 DM because it is bridged in bridge_v2
    tw.poll_once(&tx).await?;
    let mut received_msg = None;
    while let Ok(ev) = rx.try_recv() {
        if let ClientEvent::Message(m) = ev {
            received_msg = Some(m);
        }
    }
    let received_msg = received_msg.expect("expected incoming unencrypted DM");
    assert_eq!(received_msg.chat_id, conv_id);
    assert_eq!(received_msg.text, "hello unencrypted");
    assert_eq!(received_msg.user_display_name.as_deref(), Some("Astra"));

    // 3. Send message (with hyphenated chat_id & fallback media URL) -> unencrypted SendMessageCreateMutation
    let sent = tw
        .send_message(MessageToSend {
            client_name: "twitter".to_string(),
            chat_id: "3184828508-2133942871216816128".to_string(),
            text: "hi from tg".to_string(),
            media: Some(GenericMedia {
                media_type: MediaType::Photo,
                url: "https://bot.test/f/pic.jpg".to_string(),
                thumbnail: None,
                mime_type: "image/jpeg".to_string(),
                filename: Some("pic.jpg".to_string()),
                size: 100,
                width: None,
                height: None,
                telegram_file_id: None,
                is_animation: None,
                raw_data: None,
            }),
            bridged_message: Some(Box::new(GenericMessage {
                user_display_name: Some("Rikumi".to_string()),
                ..Default::default()
            })),
            ..Default::default()
        })
        .await?;

    // 4. Edit & react on the unencrypted DM
    tw.edit_message(MessageToEdit {
        client_name: "twitter".to_string(),
        chat_id: "3184828508-2133942871216816128".to_string(),
        message_id: sent.message_id.clone(),
        text: "edited text".to_string(),
        bridged_message: Some(Box::new(GenericMessage {
            user_display_name: Some("Rikumi".to_string()),
            ..Default::default()
        })),
        ..Default::default()
    })
    .await?;

    tw.apply_reaction(GenericMessageReaction {
        client_name: "twitter".to_string(),
        chat_id: "3184828508-2133942871216816128".to_string(),
        message_id: sent.message_id.clone(),
        user_id: Some("u1".to_string()),
        reaction: "👍".to_string(),
        ..Default::default()
    })
    .await?;

    let muts = sent_mutations.lock().await;
    assert_eq!(muts.len(), 3, "expected send + edit + reaction mutations");
    for m in muts.iter() {
        assert_eq!(m["conversation_id"], conv_id);
        assert!(
            m.get("encoded_message_event_signature").is_none(),
            "unencrypted mutation must not include signature"
        );
    }

    // Verify send payload thrift structure
    let raw_ev0 = base64::engine::general_purpose::STANDARD
        .decode(muts[0]["encoded_message_create_event"].as_str().unwrap())?;
    let ev0_fields = decode_thrift_struct(&raw_ev0)?;
    assert!(!ev0_fields.contains_key(&101), "unencrypted event must omit field 101");
    assert!(!ev0_fields.contains_key(&112), "unencrypted event must omit field 112");
    let pt0 = ev0_fields.get(&100).and_then(ThriftValue::as_bytes).unwrap();
    let decoded0 = decode_plaintext_message_contents(pt0)?;
    assert_eq!(decoded0.text, "Rikumi: hi from tg https://bot.test/f/pic.jpg");

    // Verify edit payload
    let raw_ev1 = base64::engine::general_purpose::STANDARD
        .decode(muts[1]["encoded_message_create_event"].as_str().unwrap())?;
    let pt1 = decode_thrift_struct(&raw_ev1)?
        .get(&100)
        .and_then(ThriftValue::as_bytes)
        .unwrap()
        .to_vec();
    let decoded_edit = decode_edit_contents(&pt1).expect("edit contents");
    assert_eq!(
        decoded_edit.updated_text,
        "Rikumi: edited text https://bot.test/f/pic.jpg"
    );

    // Verify reaction payload
    let raw_ev2 = base64::engine::general_purpose::STANDARD
        .decode(muts[2]["encoded_message_create_event"].as_str().unwrap())?;
    let pt2 = decode_thrift_struct(&raw_ev2)?
        .get(&100)
        .and_then(ThriftValue::as_bytes)
        .unwrap()
        .to_vec();
    let decoded_react = decode_reaction_contents(&pt2).expect("reaction contents");
    assert_eq!(decoded_react.emoji, "👍");
    assert!(!decoded_react.is_removal);

    // Quick sanity check on helper export
    assert!(!encode_unencrypted_message_create_event(b"x", true).is_empty());

    srv.abort();
    Ok(())
}

/// The Thrift decoder reads bytes chosen by whoever authored the event, so its
/// recursion must be bounded.
mod xchat_thrift_depth {
    use super::*;

    /// A base64 event whose detail (field 7) is a LIST nested `depth` levels
    /// deep: one list header (element type LIST, size 1) per level.
    fn nested_event(depth: usize) -> String {
        let mut body = Vec::with_capacity(depth * 5 + 8);
        body.extend_from_slice(&[0x0Fu8, 0x00, 0x07]);
        for _ in 0..depth {
            body.extend_from_slice(&[0x0F]);
            body.extend_from_slice(&1i32.to_be_bytes());
        }
        body.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00]);
        base64::engine::general_purpose::STANDARD.encode(body)
    }

    #[test]
    fn deeply_nested_event_is_rejected_instead_of_overflowing_the_stack() {
        // Without a depth limit this aborts the test process with a stack
        // overflow long before returning.
        let event = nested_event(100_000);
        assert!(
            decode_xchat_encoded_event(&event).is_none(),
            "an event nested past the limit must be rejected"
        );
    }

    #[test]
    fn nesting_within_the_limit_still_decodes() {
        let event = nested_event(16);
        let decoded = decode_xchat_encoded_event(&event)
            .expect("an event nested within the limit must decode");
        assert_eq!(decoded.conversation_id, "");
    }
}

/// Edits and reactions must not report success when X rejected them, and a
/// rejected reaction must stay retryable.
mod xchat_outgoing_errors {
    use super::*;

    const CONV: &str = "g9001";

    /// A mock X whose send mutation answers with the given statuses in order,
    /// then keeps answering with the last one. A 200 returns a created event
    /// carrying a sequence id, which is what lets a reaction find its target.
    async fn start_client(
        statuses: Vec<StatusCode>,
    ) -> Result<(
        Arc<TwitterGroupClient>,
        tokio::task::JoinHandle<()>,
        tempfile::TempDir,
        Arc<Mutex<u32>>,
    )> {
        let queue = Arc::new(Mutex::new(statuses));
        let calls = Arc::new(Mutex::new(0u32));
        let calls_out = Arc::clone(&calls);
        let mock = axum::Router::new()
            .route(
                "/graphql/YAfk8zGqRyZoqxfpotxgLA/GetInitialXChatPageQuery",
                axum::routing::get(|| async {
                    axum::Json(json!({ "data": { "get_initial_chat_page": {
                        "items": [{
                            "conversation_detail": {
                                "__typename": "XChatGroupConversationDetail",
                                "conversation_id": CONV,
                                "participants_results": [
                                    { "rest_id": "10001", "result": { "rest_id": "10001", "core": { "screen_name": "tietie_x", "name": "Bot" } } }
                                ]
                            }
                        }]
                    } } }))
                }),
            )
            .route(
                "/graphql/TWRPP7gnKwV_R8-tE-Dd3Q/SendMessageCreateMutation",
                axum::routing::post(move || {
                    let queue = Arc::clone(&queue);
                    let calls = Arc::clone(&calls);
                    async move {
                        let mut n = calls.lock().await;
                        let idx = (*n as usize).min(queue.lock().await.len() - 1);
                        *n += 1;
                        let status = queue.lock().await[idx];
                        if status != StatusCode::OK {
                            return (status, axum::Json(json!({ "errors": [{ "message": "rejected" }] })));
                        }
                        // One nested struct is enough: the client only reads
                        // fields 1 (sequence id) and 2 (message id) of it.
                        let mut ev = Vec::new();
                        ev.extend_from_slice(&[0x0Bu8, 0x00, 0x01]);
                        ev.extend_from_slice(&4i32.to_be_bytes());
                        ev.extend_from_slice(b"seq");
                        ev.extend_from_slice(&[0x0B, 0x00, 0x02]);
                        ev.extend_from_slice(&3i32.to_be_bytes());
                        ev.extend_from_slice(b"mid");
                        ev.push(0);
                        (
                            StatusCode::OK,
                            axum::Json(json!({ "data": { "xchat_send_create_message_event": {
                                "encoded_message_event": base64::engine::general_purpose::STANDARD.encode(ev)
                            } } })),
                        )
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, mock).await;
        });

        let mut conv_keys = std::collections::HashMap::new();
        conv_keys.insert(
            CONV.to_string(),
            TwitterConversationKey {
                key: hex::encode([0x55u8; 32]),
                version: "1".to_string(),
            },
        );
        let cfg = TwitterConfig {
            username: "tietie_x".to_string(),
            auth_token: "auth-tok".to_string(),
            ct0: "ct0".to_string(),
            signing_private_key: "-----BEGIN PRIVATE KEY-----\nMIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgW9VqvwCMPCdEljUS\nItUO/owLU/v8dag8ZbzUAHUPPpOhRANCAATUH6gXxnf76ZvGklLX0OqoQJ/lNP/B\n8ECByW+eFOu7xxpHa2kdvV/pafAGkF2yly8daYr5+mRiWevn2l7NuLls\n-----END PRIVATE KEY-----\n".to_string(),
            public_key_version: "1".to_string(),
            conversation_keys: conv_keys,
            poll_interval_ms: Some(600_000),
            ..Default::default()
        };
        let dir = tempdir()?;
        let client = TwitterGroupClient::with_endpoints(
            cfg,
            "Bot".to_string(),
            "https://bot.test".to_string(),
            dir.path().to_path_buf(),
            format!("http://127.0.0.1:{port}/graphql"),
            format!("http://127.0.0.1:{port}/ton"),
            format!("http://127.0.0.1:{port}/dl"),
        );
        let (tx, _rx) = mpsc::unbounded_channel();
        client.start(tx).await?;
        Ok((client, srv, dir, calls_out))
    }

    fn reaction(user: &str, message_id: &str, is_retracted: bool) -> GenericMessageReaction {
        GenericMessageReaction {
            client_name: "twitter".to_string(),
            chat_id: CONV.to_string(),
            message_id: message_id.to_string(),
            reaction: "❤".to_string(),
            is_retracted: Some(is_retracted),
            user_id: Some(user.to_string()),
            ..Default::default()
        }
    }

    /// Sends one message so the client knows a sequence id to react to.
    async fn seed_message(client: &TwitterGroupClient) -> Result<String> {
        let sent = client
            .send_message(MessageToSend {
                client_name: "twitter".to_string(),
                chat_id: CONV.to_string(),
                text: "target".to_string(),
                ..Default::default()
            })
            .await?;
        Ok(sent.message_id)
    }

    #[tokio::test]
    async fn reaction_rejected_by_x_is_reported_and_stays_retryable() -> Result<()> {
        // Sends, in order: the seed message, a rejected reaction, then a
        // retried reaction that X accepts.
        let (client, srv, _dir, sends) = start_client(vec![
            StatusCode::OK,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::OK,
        ])
        .await?;
        let mid = seed_message(&client).await?;
        let after_seed = *sends.lock().await;

        let first = client.apply_reaction(reaction("42", &mid, false)).await;
        assert!(first.is_err(), "a rejected reaction must not report success");
        assert_eq!(*sends.lock().await, after_seed + 1, "the rejected send reached X");

        // The ledger must not have moved: the same request goes to X again
        // instead of being taken for already applied.
        let second = client.apply_reaction(reaction("42", &mid, false)).await;
        assert!(second.is_ok(), "the retry succeeds");
        assert_eq!(
            *sends.lock().await,
            after_seed + 2,
            "a failed send must leave the reaction retryable"
        );

        client.stop().await?;
        srv.abort();
        Ok(())
    }

    #[tokio::test]
    async fn reaction_from_a_second_user_reuses_the_one_x_already_has() -> Result<()> {
        let (client, srv, _dir, sends) = start_client(vec![StatusCode::OK]).await?;
        let mid = seed_message(&client).await?;
        let base = *sends.lock().await;

        // First user adds the reaction: X gets one reaction event.
        client.apply_reaction(reaction("42", &mid, false)).await?;
        assert_eq!(*sends.lock().await, base + 1, "the first user's reaction reaches X");

        // Second user adds the same emoji: X already shows it, nothing is sent.
        client.apply_reaction(reaction("43", &mid, false)).await?;
        assert_eq!(
            *sends.lock().await,
            base + 1,
            "a second user's reaction must not be sent again"
        );

        // First user removes it: the second still holds it, nothing is sent.
        client.apply_reaction(reaction("42", &mid, true)).await?;
        assert_eq!(
            *sends.lock().await,
            base + 1,
            "removing one holder must not remove the reaction while another holds it"
        );

        // Second user removes it: now the removal reaches X.
        client.apply_reaction(reaction("43", &mid, true)).await?;
        assert_eq!(
            *sends.lock().await,
            base + 2,
            "the last removal reaches X"
        );

        client.stop().await?;
        srv.abort();
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_add_and_remove_both_reach_x() -> Result<()> {
        // The ledger is updated before the send so that a removal arriving
        // while the add is still in flight is not taken for a no-op.
        let (client, srv, _dir, sends) = start_client(vec![StatusCode::OK]).await?;
        let mid = seed_message(&client).await?;
        let base = *sends.lock().await;

        let add = client.apply_reaction(reaction("42", &mid, false));
        let remove = client.apply_reaction(reaction("42", &mid, true));
        let (a, r) = tokio::join!(add, remove);
        a?;
        r?;
        assert_eq!(
            *sends.lock().await,
            base + 2,
            "an add and a remove from the same user both reach X"
        );

        client.stop().await?;
        srv.abort();
        Ok(())
    }

    #[tokio::test]
    async fn edit_rejected_by_x_is_reported() -> Result<()> {
        let (client, srv, _dir, _sends) =
            start_client(vec![StatusCode::OK, StatusCode::INTERNAL_SERVER_ERROR]).await?;
        let mid = seed_message(&client).await?;

        let outcome = client
            .edit_message(MessageToEdit {
                client_name: "twitter".to_string(),
                chat_id: CONV.to_string(),
                message_id: mid,
                text: "edited".to_string(),
                ..Default::default()
            })
            .await;
        assert!(outcome.is_err(), "a rejected edit must not report success");

        client.stop().await?;
        srv.abort();
        Ok(())
    }
}

/// Cached XChat media is served to the other platforms by URL; old files must
/// not pile up on disk.
mod xchat_media_cache {
    use super::*;
    use tietie_bot::clients::twitter::crypto::prune_xchat_media;

    #[tokio::test]
    async fn prune_removes_expired_media_and_keeps_the_rest() -> Result<()> {
        let dir = tempdir()?;
        let old = dir.path().join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let fresh = dir.path().join("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        let unrelated = dir.path().join("notes.txt");
        std::fs::write(&old, b"old")?;
        std::fs::write(&fresh, b"fresh")?;
        std::fs::write(&unrelated, b"keep")?;

        let now = std::time::SystemTime::now();
        let two_days = std::time::Duration::from_secs(48 * 60 * 60);
        // Age the old media and the unrelated file, so only the name filter
        // can keep the latter.
        let old_time = now - two_days;
        for path in [&old, &unrelated] {
            let f = std::fs::OpenOptions::new().write(true).open(path)?;
            f.set_modified(old_time)?;
            drop(f);
        }

        let removed = prune_xchat_media(dir.path(), std::time::Duration::from_secs(60 * 60)).await;

        assert_eq!(removed, 1, "only the expired media file is removed");
        assert!(!old.exists(), "expired media is gone");
        assert!(fresh.exists(), "recent media is kept");
        assert!(unrelated.exists(), "files that are not media tokens are kept");
        Ok(())
    }
}

#[tokio::test]
async fn sg_log_fixes_redaction_retries_puppets_and_discord_edge_cases() -> Result<()> {
    use std::sync::atomic::AtomicU32;
    use tietie_bot::log_sink::redact_url_secrets;

    // 1. URL secret redaction covers both Telegram bot tokens and Discord webhook tokens
    let raw_err = "error sending request for url (https://api.telegram.org/bot5141199008:AAFQZNVGz04yYOpA9rfetIpjVreJrm41REg/getUpdates) and https://discord.com/api/v10/webhooks/1488459674062815375/Se8UVv68YzFJ7Snb0btg0mvpwDFLrrGzun3Qt4Bsh5SRdmjroUSpBW5A3HD8NG_jlGdd?wait=true";
    let redacted = redact_url_secrets(raw_err);
    assert!(!redacted.contains("AAFQZNVGz04yYOpA9rfetIpjVreJrm41REg"));
    assert!(!redacted.contains("Se8UVv68YzFJ7Snb0btg0mvpwDFLrrGzun3Qt4Bsh5SRdmjroUSpBW5A3HD8NG_jlGdd"));
    assert!(redacted.contains("/webhooks/1488459674062815375/[redacted]?wait=true"));

    // 2. Matrix custom puppet caches 401 M_UNKNOWN_TOKEN until the user replaces the token
    let whoami_calls = Arc::new(AtomicU32::new(0));
    let wc = Arc::clone(&whoami_calls);
    let mock_mx_app = axum::Router::new()
        .route(
            "/_matrix/client/v3/account/whoami",
            axum::routing::get(move |headers: axum::http::HeaderMap| {
                let c = Arc::clone(&wc);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if auth.contains("NEW_VALID_TOKEN") {
                        (
                            StatusCode::OK,
                            axum::Json(json!({ "user_id": "@alice:example.test" })),
                        )
                    } else {
                        (
                            StatusCode::UNAUTHORIZED,
                            axum::Json(json!({
                                "errcode": "M_UNKNOWN_TOKEN",
                                "error": "Token is not active"
                            })),
                        )
                    }
                }
            }),
        )
        .route(
            "/_matrix/client/v3/rooms/{room}/state/m.room.member/{uid}",
            axum::routing::get(|| async { axum::Json(json!({ "membership": "join" })) }),
        )
        .route(
            "/_matrix/client/v3/rooms/{room}/send/{ev_type}/{txn}",
            axum::routing::put(|| async { axum::Json(json!({ "event_id": "$ev1" })) }),
        );
    let mx_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let mx_port = mx_listener.local_addr()?.port();
    let mx_srv = tokio::spawn(async move {
        let _ = axum::serve(mx_listener, mock_mx_app).await;
    });

    let dir = tempdir()?;
    let db = Database::open(dir.path().join("fixes.db"))?;
    db.init_all().await?;
    let mx_base = format!("http://127.0.0.1:{mx_port}");
    db.set_puppet(
        "telegram",
        "432451705",
        "matrix",
        &format!("EXPIRED_TOKEN@{mx_base}"),
    )
    .await?;

    let mx = MatrixUserBotClient::new(
        mx_base.clone(),
        "HOST_TOKEN".to_string(),
        "http://127.0.0.1:9999".to_string(),
        dir.path().join("mx-store.json"),
    );
    mx.set_database(db.clone()).await;

    let make_mx_msg = |txt: &str| MessageToSend {
        client_name: "matrix".to_string(),
        chat_id: "!r:test".to_string(),
        text: txt.to_string(),
        bridged_message: Some(Box::new(GenericMessage {
            client_name: "telegram".to_string(),
            user_id: "432451705".to_string(),
            user_display_name: Some("Alice".to_string()),
            ..Default::default()
        })),
        ..Default::default()
    };
    mx.send_message(make_mx_msg("msg1")).await?;
    mx.send_message(make_mx_msg("msg2")).await?;
    mx.send_message(make_mx_msg("msg3")).await?;
    assert_eq!(
        whoami_calls.load(Ordering::SeqCst),
        1,
        "expired Matrix custom puppet token must only trigger /whoami once"
    );
    // Replacing the token in DB automatically invalidates the negative cache
    db.set_puppet(
        "telegram",
        "432451705",
        "matrix",
        &format!("NEW_VALID_TOKEN@{mx_base}"),
    )
    .await?;
    let sent_after_fix = mx.send_message(make_mx_msg("msg4")).await?;
    assert_eq!(sent_after_fix.user_id, "@alice:example.test");
    assert_eq!(whoami_calls.load(Ordering::SeqCst), 2);
    mx_srv.abort();

    // 3. Telegram: 401 puppet negative cache, reply-target-missing retry, ignorable reaction 400
    let tg_getchat_calls = Arc::new(AtomicU32::new(0));
    let tg_send_calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let gc = Arc::clone(&tg_getchat_calls);
    let sc = Arc::clone(&tg_send_calls);
    let mock_tg_app = axum::Router::new().route(
        "/bot{tok}/{method}",
        axum::routing::post(
            move |axum::extract::Path((tok, method)): axum::extract::Path<(String, String)>,
                  axum::Json(payload): axum::Json<Value>| {
                let gc = Arc::clone(&gc);
                let sc = Arc::clone(&sc);
                async move {
                    if tok == "111111:BAD_PUPPET_TOKEN" && method == "getChat" {
                        gc.fetch_add(1, Ordering::SeqCst);
                        return axum::Json(json!({
                            "ok": false,
                            "error_code": 401,
                            "description": "Unauthorized"
                        }));
                    }
                    if method == "sendMessage" {
                        sc.lock().await.push(payload.clone());
                        if payload.get("reply_to_message_id").is_some() {
                            return axum::Json(json!({
                                "ok": false,
                                "error_code": 400,
                                "description": "Bad Request: message to be replied not found"
                            }));
                        }
                        return axum::Json(json!({
                            "ok": true,
                            "result": {
                                "message_id": 77,
                                "chat": { "id": -1001, "type": "supergroup" },
                                "text": payload.get("text").and_then(|v| v.as_str()).unwrap_or("")
                            }
                        }));
                    }
                    if method == "setMessageReaction" {
                        return axum::Json(json!({
                            "ok": false,
                            "error_code": 400,
                            "description": "Bad Request: message to react not found"
                        }));
                    }
                    axum::Json(json!({ "ok": true, "result": {} }))
                }
            },
        ),
    );
    let tg_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let tg_port = tg_listener.local_addr()?.port();
    let tg_srv = tokio::spawn(async move {
        let _ = axum::serve(tg_listener, mock_tg_app).await;
    });
    db.set_puppet("matrix", "@bad:m", "telegram", "111111:BAD_PUPPET_TOKEN")
        .await?;
    let tg = TelegramBotClient::with_api_root(
        "999999:HOST_TG_TOKEN".to_string(),
        format!("http://127.0.0.1:{tg_port}"),
        "http://127.0.0.1:9999".to_string(),
        db.clone(),
    );
    for text in ["first", "second"] {
        tg.send_message(MessageToSend {
            client_name: "telegram".to_string(),
            chat_id: "-1001".to_string(),
            text: text.to_string(),
            message_id_replied: Some("40404".to_string()),
            bridged_message: Some(Box::new(GenericMessage {
                client_name: "matrix".to_string(),
                user_id: "@bad:m".to_string(),
                user_display_name: Some("BadUser".to_string()),
                ..Default::default()
            })),
            ..Default::default()
        })
        .await?;
    }
    assert_eq!(
        tg_getchat_calls.load(Ordering::SeqCst),
        1,
        "401 Unauthorized Telegram puppet token must be negatively cached after first failure"
    );
    // Reaction on deleted message should silently succeed
    tg.apply_reaction(GenericMessageReaction {
        client_name: "telegram".to_string(),
        chat_id: "-1001".to_string(),
        message_id: "40404".to_string(),
        reaction: "👍".to_string(),
        ..Default::default()
    })
    .await?;
    tg_srv.abort();

    // 4. DiscordBot: 429 retry, >2000 char splitting, 50005 webhook edit fallback, 10014 reaction tolerance
    let dc_rate_hits = Arc::new(AtomicU32::new(0));
    let dc_webhook_posts = Arc::new(Mutex::new(Vec::<Value>::new()));
    let dc_webhook_edits = Arc::new(Mutex::new(Vec::<Value>::new()));
    let dc_reaction_paths = Arc::new(Mutex::new(Vec::<String>::new()));
    let rh = Arc::clone(&dc_rate_hits);
    let wp = Arc::clone(&dc_webhook_posts);
    let we = Arc::clone(&dc_webhook_edits);
    let rp = Arc::clone(&dc_reaction_paths);
    let mock_dcb_app = axum::Router::new()
        .route(
            "/channels/{ch}/webhooks",
            axum::routing::get(|| async {
                axum::Json(json!([{
                    "id": "wh1",
                    "token": "wh_secret_tok",
                    "application_id": "app1"
                }]))
            }),
        )
        .route(
            "/webhooks/{id}/{tok}",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                let rh = Arc::clone(&rh);
                let wp = Arc::clone(&wp);
                async move {
                    if rh.fetch_add(1, Ordering::SeqCst) == 0 {
                        return (
                            StatusCode::TOO_MANY_REQUESTS,
                            axum::Json(json!({ "message": "You are being rate limited.", "retry_after": 0.02 })),
                        );
                    }
                    let mut list = wp.lock().await;
                    let idx = list.len() + 1;
                    list.push(body.clone());
                    (
                        StatusCode::OK,
                        axum::Json(json!({
                            "id": format!("wh-msg-{idx}"),
                            "content": body["content"],
                            "channel_id": "ch1",
                            "author": { "id": "wh1", "username": "Alice" }
                        })),
                    )
                }
            }),
        )
        .route(
            "/channels/{ch}/messages/{mid}",
            axum::routing::patch(|| async {
                (
                    StatusCode::FORBIDDEN,
                    axum::Json(json!({
                        "code": 50005,
                        "message": "Cannot edit a message authored by another user"
                    })),
                )
            }),
        )
        .route(
            "/webhooks/{id}/{tok}/messages/{mid}",
            axum::routing::patch(move |axum::Json(body): axum::Json<Value>| {
                let we = Arc::clone(&we);
                async move {
                    we.lock().await.push(body);
                    (StatusCode::OK, axum::Json(json!({ "id": "old-wh-msg" })))
                }
            }),
        )
        .route(
            "/channels/{ch}/messages/{mid}/reactions/{emoji}/@me",
            axum::routing::put(
                move |axum::extract::Path((_, _, emoji)): axum::extract::Path<(
                    String,
                    String,
                    String,
                )>| {
                    let rp = Arc::clone(&rp);
                    async move {
                        rp.lock().await.push(emoji.clone());
                        if emoji.contains("unknown") {
                            return (
                                StatusCode::BAD_REQUEST,
                                axum::Json(json!({ "code": 10014, "message": "Unknown Emoji" })),
                            );
                        }
                        (StatusCode::NO_CONTENT, axum::Json(Value::Null))
                    }
                },
            ),
        );
    let dcb_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let dcb_port = dcb_listener.local_addr()?.port();
    let dcb_srv = tokio::spawn(async move {
        let _ = axum::serve(dcb_listener, mock_dcb_app).await;
    });

    let dcb = DiscordBotClient::with_api_base(
        "bot-tok".to_string(),
        "app1".to_string(),
        "Bot".to_string(),
        format!("http://127.0.0.1:{dcb_port}"),
        db.clone(),
    );
    // Long message (>2000 chars) hits 429 once then splits cleanly into 2 webhook chunks
    let long_text = format!("{} {}", "甲".repeat(1500), "乙".repeat(1000));
    dcb.send_message(MessageToSend {
        client_name: "discord-bot".to_string(),
        chat_id: "ch1".to_string(),
        text: long_text,
        bridged_message: Some(Box::new(GenericMessage {
            client_name: "telegram".to_string(),
            user_id: "u1".to_string(),
            user_display_name: Some("Alice".to_string()),
            ..Default::default()
        })),
        ..Default::default()
    })
    .await?;
    let posts = dc_webhook_posts.lock().await;
    assert_eq!(posts.len(), 2, "2501-char message must split into 2 Discord messages");
    assert!(posts
        .iter()
        .all(|p| p["content"].as_str().unwrap_or("").chars().count() <= 2000));
    drop(posts);

    // Editing a webhook-authored message whose ID is NOT in memory (e.g. post-restart) recovers from 50005
    dcb.edit_message(MessageToEdit {
        client_name: "discord-bot".to_string(),
        chat_id: "ch1".to_string(),
        message_id: "pre-restart-wh-msg".to_string(),
        text: "edited cleanly".to_string(),
        bridged_message: Some(Box::new(GenericMessage {
            client_name: "telegram".to_string(),
            user_id: "u1".to_string(),
            user_display_name: Some("Alice".to_string()),
            ..Default::default()
        })),
        ..Default::default()
    })
    .await?;
    assert_eq!(dc_webhook_edits.lock().await.len(), 1);
    assert_eq!(dc_webhook_edits.lock().await[0]["content"], "edited cleanly");

    // Unsupported reaction emoji returning 10014 does not fail bridging
    dcb.apply_reaction(GenericMessageReaction {
        client_name: "discord-bot".to_string(),
        chat_id: "ch1".to_string(),
        message_id: "m1".to_string(),
        reaction: "unknown_custom_emoji".to_string(),
        ..Default::default()
    })
    .await?;

    dcb_srv.abort();
    Ok(())
}
