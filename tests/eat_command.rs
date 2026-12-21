//! /eat keeps the TypeScript behaviour: list, clear, a per-user cap, and a
//! wikipedia existence check before a menu is saved.

use std::sync::Arc;

use anyhow::Result;
use axum::http::StatusCode;
use tempfile::tempdir;

use tietie_bot::clients::{ClientSet, GenericMessage};
use tietie_bot::commands::{eat, CommandContext};
use tietie_bot::config::AppConfig;
use tietie_bot::db::Database;

async fn context() -> Result<(CommandContext, tempfile::TempDir)> {
    let dir = tempdir()?;
    let db = Database::open(dir.path().join("eat.db"))?;
    db.init_all().await?;
    let clients = ClientSet::new(db.clone(), None);
    let ctx = CommandContext {
        config: Arc::new(AppConfig::default()),
        db,
        clients,
        telegram: None,
        http: reqwest::Client::new(),
    };
    Ok((ctx, dir))
}

fn eat_message(text: &str) -> GenericMessage {
    GenericMessage {
        client_name: "mock".to_string(),
        chat_id: "chat-1".to_string(),
        user_id: "user-1".to_string(),
        text: text.to_string(),
        ..Default::default()
    }
}

/// Point the wikipedia check at one shared local server for the whole test
/// binary: `不存在的菜` answers 404, everything else 200.
fn wiki_base() -> &'static str {
    static BASE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BASE.get_or_init(|| {
        let mock = axum::Router::new().route(
            "/wiki/{name}",
            axum::routing::get(
                |axum::extract::Path(name): axum::extract::Path<String>| async move {
                    if name == "不存在的菜" {
                        StatusCode::NOT_FOUND
                    } else {
                        StatusCode::OK
                    }
                },
            ),
        );
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = listener.local_addr().unwrap().port();
                tx.send(port).unwrap();
                let _ = axum::serve(listener, mock).await;
            });
        });
        let port = rx.recv().unwrap();
        let base = format!("http://127.0.0.1:{port}");
        std::env::set_var("TIETIE_WIKI_BASE", &base);
        base
    })
}

#[tokio::test]
async fn eat_sets_a_menu_and_lists_it() -> Result<()> {
    let (ctx, _dir) = context().await?;
    let _ = wiki_base();

    let reply = eat::handle_slash_command(&ctx, &mut eat_message("/eat 拉面 寿司")).await;
    let reply = reply.expect("reply");
    assert!(reply.contains("拉面") && reply.contains("寿司"), "reply: {reply}");

    let listed = eat::handle_slash_command(&ctx, &mut eat_message("/eat list"))
        .await
        .expect("list reply");
    assert!(listed.contains("拉面"), "listed: {listed}");
    Ok(())
}

#[tokio::test]
async fn eat_rejects_more_than_the_per_user_cap() -> Result<()> {
    let (ctx, _dir) = context().await?;
    let names: Vec<String> = (0..11).map(|i| format!("食物{i}")).collect();
    let reply = eat::handle_slash_command(&ctx, &mut eat_message(&format!("/eat {}", names.join(" "))))
        .await
        .expect("reply");
    assert!(
        reply.contains("不可推荐超过 10 种"),
        "expected the cap message, got: {reply}"
    );
    Ok(())
}

#[tokio::test]
async fn eat_refuses_names_wikipedia_does_not_have() -> Result<()> {
    let (ctx, _dir) = context().await?;
    let _ = wiki_base();

    let reply = eat::handle_slash_command(&ctx, &mut eat_message("/eat 不存在的菜"))
        .await
        .expect("reply");
    assert!(
        reply.contains("未在维基百科收录") && reply.contains("不存在的菜"),
        "expected the wikipedia message, got: {reply}"
    );
    Ok(())
}

#[tokio::test]
async fn eat_clear_empties_the_menu() -> Result<()> {
    let (ctx, _dir) = context().await?;
    let _ = wiki_base();
    eat::handle_slash_command(&ctx, &mut eat_message("/eat 拉面")).await;
    let cleared = eat::handle_slash_command(&ctx, &mut eat_message("/eat clear"))
        .await
        .expect("clear reply");
    assert!(cleared.contains("已成功清除"), "cleared: {cleared}");
    let listed = eat::handle_slash_command(&ctx, &mut eat_message("/eat list"))
        .await
        .expect("list reply");
    assert!(listed.contains("你还未在本会话内推荐"), "listed: {listed}");
    Ok(())
}

#[tokio::test]
async fn eat_picks_from_what_was_added() -> Result<()> {
    let (ctx, _dir) = context().await?;
    let _ = wiki_base();
    eat::handle_slash_command(&ctx, &mut eat_message("/eat 拉面")).await;
    let picked = eat::handle_slash_command(&ctx, &mut eat_message("/eat"))
        .await
        .expect("pick reply");
    assert!(picked.contains("拉面"), "picked: {picked}");
    Ok(())
}
