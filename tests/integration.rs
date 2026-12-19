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
    decode_reaction_contents, decode_thrift_struct, decrypt_secret_stream, decrypt_with_secretbox,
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
use tietie_bot::commands::count::eval_mc_count;
use tietie_bot::commands::expand::expand_braces;
use tietie_bot::commands::jieba::run_jieba;
use tietie_bot::commands::pk::run_pk;
use tietie_bot::commands::{
    bridge as bridge_cmd, command_specs, handle_incoming_message, CommandContext,
};
use tietie_bot::config::{AppConfig, TwitterConfig, TwitterConversationKey};
use tietie_bot::db::bridge::format_bridge_migration_report;
use tietie_bot::db::Database;
use tietie_bot::log_sink::{LogLevel, LogSink, LogSinkOptions};
use tietie_bot::server::{build_router, sanitize_server_path, ServerState};
use tietie_bot::utils::update::{
    branch_slug, parse_github_repo_slug, run_update_pipeline, UpdateOptions, UpdateOutcome,
    UpdateTarget,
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

    // Database stores roundtrip
    db.set_my_foods(&["ramen".to_string()], "c1", "u1").await?;
    assert_eq!(db.get_my_foods("c1", "u1").await?.len(), 1);
    db.add_drinks(&["tea".to_string()], "c1").await?;
    assert_eq!(db.pick_drink("c1").await?, Some("tea".to_string()));
    db.set_autoreact("tg", "c1", "kw", "👍").await?;
    assert_eq!(db.get_autoreact("tg", "c1").await?.len(), 1);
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

    // Built-in commands + compile-time auto-discovery registry check
    let specs = command_specs();
    assert!(specs.iter().any(|s| s.command == "bridge"));
    assert!(specs.iter().any(|s| s.command == "isrust"));
    assert!(specs.iter().any(|s| s.command == "set_video"));
    assert!(!specs.iter().any(|s| s.command == "privacy"));
    assert!(!specs.iter().any(|s| s.command == "nbnhhsh"));
    assert_eq!(expand_braces("a{b,c{d,e}}f"), vec!["abf", "acdf", "acef"]);
    assert_eq!(eval_mc_count("/count 64*27+1").as_deref(), Some("1盒 零1个"));
    assert!(run_pk(&GenericMessage {
        text: "/pk a b".to_string(),
        ..Default::default()
    })
    .is_some());
    assert!(run_jieba(&GenericMessage {
        text: "/jieba 我爱北京天安门".to_string(),
        ..Default::default()
    })
    .unwrap()
    .contains("北京"));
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
        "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",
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
    let media = extract_discord_media(&[json!({
        "url": "https://cdn.discordapp.com/a.png",
        "content_type": "image/png",
        "size": 1234
    })])
    .expect("single attachment extracted");
    assert_eq!(media.media_type, MediaType::Photo);

    let sent_payloads = Arc::new(Mutex::new(Vec::<Value>::new()));
    let sp = Arc::clone(&sent_payloads);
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
                    axum::Json(json!({ "id": id, "name": "general" })),
                )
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

    let ctx = CommandContext {
        config: Arc::new(AppConfig::default()),
        db: db.clone(),
        clients: clients.clone(),
        telegram: Some(tg),
        http: reqwest::Client::new(),
    };

    // 1. /s save & send on matrix (with disable_bridging)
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
    assert_eq!(
        db.get_sticker("u1", "matrix", "cat")
            .await?
            .map(|s| s.telegram_file_id)
            .as_deref(),
        Some("tg-sticker-42")
    );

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

    // 2. /set_video & trigger custom /dance video reply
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

    // 3. /update on & /isrust probe
    handle_incoming_message(
        &ctx,
        GenericMessage {
            client_name: "matrix".to_string(),
            chat_id: "!r:m".to_string(),
            message_id: "m5".to_string(),
            user_id: "u1".to_string(),
            text: "/update on".to_string(),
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
        .any(|m| m.text == "Yes, I am on Rust."));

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

    let mock_gh = axum::Router::new()
        .route(
            "/repos/rikumi/tietie-bot/actions/workflows/build.yml/runs",
            axum::routing::get(|axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>| async move {
                let sha = q.get("head_sha").map(String::as_str).unwrap_or("");
                let run = if sha == "sha-fail" {
                    json!({ "id": 201, "status": "completed", "conclusion": "failure", "html_url": "https://github.com/rikumi/tietie-bot/actions/runs/201" })
                } else {
                    json!({ "id": 202, "status": "completed", "conclusion": "success", "html_url": "https://github.com/rikumi/tietie-bot/actions/runs/202" })
                };
                axum::Json(json!({ "workflow_runs": [run] }))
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
