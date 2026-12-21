use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use tokio::sync::mpsc;
use tracing_subscriber::EnvFilter;

use tietie_bot::clients::discord::DiscordUserBotClient;
use tietie_bot::clients::discord_bot::DiscordBotClient;
use tietie_bot::clients::matrix::MatrixUserBotClient;
use tietie_bot::clients::telegram::TelegramBotClient;
use tietie_bot::clients::twitter::TwitterGroupClient;
use tietie_bot::clients::{ClientEvent, ClientSet};
use tietie_bot::commands::js_runtime::{resolve_commands_dir, JsCommandRuntime};
use tietie_bot::commands::{
    all_command_specs, handle_incoming_message, handle_sent_message, CommandContext,
};
use tietie_bot::config::{AppConfig, MatrixFederationConfig};
use tietie_bot::db::bridge::format_bridge_migration_report;
use tietie_bot::db::Database;
use tietie_bot::log_sink::{LogLevel, LogSink, LogSinkOptions};
use tietie_bot::clients::matrix::federation::MatrixFederationServer;
use tietie_bot::server::{build_router, ServerState};

fn resolve_repo_root() -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    if cwd.join("config.json").exists() {
        cwd
    } else if cwd.parent().is_some_and(|p| p.join("config.json").exists()) {
        cwd.parent().unwrap().to_path_buf()
    } else {
        cwd
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let cli_args: Vec<String> = std::env::args().skip(1).collect();
    let commands_dir = resolve_commands_dir(&cli_args, &cwd);
    let root = resolve_repo_root();
    let config_path = std::env::var("TIETIE_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|_| root.join("config.json"));
    let db_path = std::env::var("TIETIE_DB")
        .map(PathBuf::from)
        .unwrap_or_else(|_| root.join("database.db"));

    let config = Arc::new(AppConfig::load_from_path(&config_path)?);
    let log_sink = config.log.as_ref().and_then(|log_cfg| {
        let chat_id = log_cfg.chat_id_string()?;
        let token = log_cfg
            .token
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| config.telegram.as_ref().map(|t| t.token.as_str()))
            .filter(|s| !s.is_empty())?
            .to_string();
        let forward_all = log_cfg.level.as_deref() == Some("all");
        let sink = LogSink::new(LogSinkOptions {
            token,
            chat_id,
            forward_all,
            secrets: config.collect_secrets(),
            flush_interval: Duration::from_secs(3),
            api_root: "https://api.telegram.org".to_string(),
        });
        Some(sink)
    });

    if let Some(sink) = &log_sink {
        sink.log(
            LogLevel::Warn,
            "[LogSink] Forwarding warnings and errors to this chat (Rust)",
        )
        .await;
    }

    let db = Database::open(&db_path)?;
    db.init_all().await?;

    let clients = ClientSet::new(db.clone(), log_sink.clone());
    let server_root = config.server_root();
    let xchat_cache_dir = root.join("cache").join("xmedia");

    let mut telegram_client: Option<Arc<TelegramBotClient>> = None;
    if let Some(tg_cfg) = &config.telegram {
        if !tg_cfg.token.trim().is_empty() {
            let ffmpeg_path = config
                .twitter
                .as_ref()
                .and_then(|t| t.ffmpeg_path.clone())
                .unwrap_or_else(|| "ffmpeg".to_string());
            let tg = TelegramBotClient::with_api_root_and_ffmpeg(
                tg_cfg.token.clone(),
                "https://api.telegram.org".to_string(),
                server_root.clone(),
                db.clone(),
                ffmpeg_path,
            );
            clients.register_client(Arc::clone(&tg) as _).await;
            telegram_client = Some(tg);
        }
    }

    if let Some(dc_cfg) = &config.discord {
        if !dc_cfg.token.trim().is_empty() {
            let dc = DiscordUserBotClient::new(dc_cfg.token.clone(), dc_cfg.username.clone());
            clients.register_client(dc as _).await;
        }
    }

    if let Some(dcb_cfg) = &config.discord_bot {
        if !dcb_cfg.token.trim().is_empty() {
            let dcb = DiscordBotClient::new(
                dcb_cfg.token.clone(),
                dcb_cfg.client_id.clone(),
                config.general_name.clone(),
                db.clone(),
            );
            clients.register_client(dcb as _).await;
        }
    }

    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?;

    let fed_cfg = MatrixFederationConfig::from_app_config(&config, &root);
    let matrix_federation = match MatrixFederationServer::new(fed_cfg, db.clone(), http.clone()).await
    {
        Ok(fed) => {
            tracing::info!(
                "[MatrixFed] Federation puppet homeserver enabled as {} (key={})",
                fed.server_name(),
                fed.keys.key_id
            );
            Arc::clone(&fed).start_outbound_worker();
            Some(fed)
        }
        Err(err) => {
            tracing::error!("[MatrixFed] Failed to initialize federation server: {err:#}");
            None
        }
    };

    let mut matrix_client: Option<Arc<MatrixUserBotClient>> = None;
    if let Some(mx_cfg) = &config.matrix {
        if !mx_cfg.token.trim().is_empty() {
            let mx = MatrixUserBotClient::new(
                mx_cfg.server.clone(),
                mx_cfg.token.clone(),
                server_root.clone(),
                root.join("matrix-bot-storage.json"),
            );
            mx.set_database(db.clone()).await;
            if let Some(fed) = &matrix_federation {
                mx.set_federation(Arc::clone(fed)).await;
            }
            clients.register_client(Arc::clone(&mx) as _).await;
            matrix_client = Some(mx);
        }
    }

    if let Some(tw_cfg) = &config.twitter {
        if !tw_cfg.auth_token.trim().is_empty() && !tw_cfg.ct0.trim().is_empty() {
            let tw = TwitterGroupClient::new(
                tw_cfg.clone(),
                config.general_name.clone(),
                server_root.clone(),
                xchat_cache_dir.clone(),
            );
            tw.attach_database(db.clone());
            if let Some(sink) = &log_sink {
                tw.attach_log_sink(Arc::clone(sink));
            }
            clients.register_client(tw as _).await;
        }
    }

    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<ClientEvent>();
    clients.start_all(event_tx).await;

    {
        let clients_sync = Arc::clone(&clients);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            clients_sync.sync_all_bridged_members().await;
        });
    }

    if let Some(report) = db.consume_bridge_migration_report().await {
        let clients_for_titles = Arc::clone(&clients);
        let chunks = format_bridge_migration_report(
            &report,
            move |c, id| {
                let cs = Arc::clone(&clients_for_titles);
                async move { cs.get_chat_title(&c, &id).await }
            },
            1400,
        )
        .await;
        for chunk in chunks {
            clients.emit_log(LogLevel::Warn, chunk).await;
        }
    }

    let js_commands = match JsCommandRuntime::start(
        &commands_dir,
        db.clone(),
        Arc::clone(&config),
        Arc::clone(&clients),
        telegram_client.clone(),
    )
    .await
    {
        Ok(rt) => rt,
        Err(err) => {
            tracing::error!("[JsCommands] Failed to start JS command runtime: {err:#}");
            None
        }
    };

    let specs = all_command_specs(js_commands.as_ref());
    clients.set_command_list(&specs).await;

    let server_state = ServerState {
        config: Arc::clone(&config),
        db: db.clone(),
        telegram: telegram_client.clone(),
        matrix: matrix_client,
        matrix_federation,
        clients: Some(Arc::clone(&clients)),
        log_sink: log_sink.clone(),
        xchat_cache_dir,
        http: http.clone(),
        update_options: None,
    };
    let port = config.server.port;
    let router = build_router(server_state);
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
    tracing::info!("[Server] Listening on 0.0.0.0:{port}");
    tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, router).await {
            tracing::error!("[Server] Fatal serve error: {err:#}");
        }
    });

    // Notify update receivers on startup
    clients
        .notify_all_update_receivers("tietie-bot (Rust) 已成功重新启动", None)
        .await;

    let cmd_ctx = CommandContext {
        config: Arc::clone(&config),
        db: db.clone(),
        clients: Arc::clone(&clients),
        telegram: telegram_client,
        http,
        js_commands,
    };

    while let Some(ev) = event_rx.recv().await {
        let ctx = cmd_ctx.clone();
        tokio::spawn(async move {
            match ev {
                ClientEvent::Message(msg) => handle_incoming_message(&ctx, msg).await,
                ClientEvent::EditMessage(msg) => ctx.clients.bridge_edited_message(msg).await,
                ClientEvent::Reaction(react) => ctx.clients.bridge_reaction(react).await,
                ClientEvent::ChatMembers {
                    client_name,
                    chat_id,
                    members,
                } => {
                    ctx.clients
                        .handle_chat_members(&client_name, &chat_id, members)
                        .await;
                }
                ClientEvent::MemberChanged(member_ev) => {
                    ctx.clients.handle_member_changed(member_ev).await;
                }
                ClientEvent::BotMessage(msg) => {
                    let _ = ctx.clients.send_bot_message(msg).await;
                }
                ClientEvent::SentMessage(msg) => handle_sent_message(&ctx, &msg).await,
            }
        });
    }

    Ok(())
}
