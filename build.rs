use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn scan_rs_modules(dir: &Path, skip: &[&str]) -> Vec<(String, PathBuf, String)> {
    println!("cargo:rerun-if-changed={}", dir.display());
    let mut entries = Vec::new();
    if let Ok(rd) = fs::read_dir(dir) {
        for entry in rd.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if skip.contains(&stem) {
                continue;
            }
            println!("cargo:rerun-if-changed={}", path.display());
            let source = fs::read_to_string(&path).unwrap_or_default();
            entries.push((stem.to_string(), path, source));
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
}

fn path_literal(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    format!("{s:?}")
}

fn generate_commands_registry(manifest_dir: &Path, out_dir: &Path) {
    let commands_dir = manifest_dir.join("src").join("commands");
    let modules = scan_rs_modules(&commands_dir, &["mod", "helpers", "js_runtime"]);

    let mut code = String::new();
    for (name, path, _) in &modules {
        code.push_str(&format!(
            "#[path = {}]\npub mod {name};\n",
            path_literal(path)
        ));
    }

    code.push_str("\npub fn command_specs() -> Vec<crate::clients::BotCommandSpec> {\n    vec![\n");
    for (name, _, src) in &modules {
        if src.contains("pub const USAGE:") {
            code.push_str(&format!(
                "        crate::clients::BotCommandSpec {{ command: {name:?}.to_string(), description: {name}::USAGE.to_string() }},\n"
            ));
        }
    }
    code.push_str("    ]\n}\n");

    code.push_str(
        "\npub async fn dispatch_registered_command(\n    ctx: &CommandContext,\n    cmd: &str,\n    message: &mut crate::clients::GenericMessage,\n) -> CommandOutcome {\n    match cmd {\n",
    );
    for (name, _, src) in &modules {
        if !src.contains("pub async fn handle_slash_command") {
            continue;
        }
        if src.contains("pub const ALIASES:") {
            code.push_str(&format!(
                "        c if c == {name:?} || {name}::ALIASES.contains(&c) => CommandOutcome::Handled({name}::handle_slash_command(ctx, message).await),\n"
            ));
        } else {
            code.push_str(&format!(
                "        {name:?} => CommandOutcome::Handled({name}::handle_slash_command(ctx, message).await),\n"
            ));
        }
    }
    code.push_str("        _ => CommandOutcome::NotFound,\n    }\n}\n");

    code.push_str(
        "\n#[allow(unused_variables)]\npub async fn dispatch_all_message_handlers(\n    ctx: &CommandContext,\n    message: &crate::clients::GenericMessage,\n) {\n",
    );
    for (name, _, src) in &modules {
        if src.contains("pub async fn handle_all_messages") {
            code.push_str(&format!("    {name}::handle_all_messages(ctx, message).await;\n"));
        }
    }
    code.push_str("}\n");

    code.push_str(
        "\n#[allow(unused_variables)]\npub async fn dispatch_general_handlers(\n    ctx: &CommandContext,\n    message: &crate::clients::GenericMessage,\n) {\n",
    );
    for (name, _, src) in &modules {
        if src.contains("pub async fn handle_message") {
            code.push_str(&format!("    {name}::handle_message(ctx, message).await;\n"));
        }
    }
    code.push_str("}\n");

    code.push_str(
        "\n#[allow(unused_variables)]\npub async fn dispatch_unknown_slash_handlers(\n    ctx: &CommandContext,\n    cmd: &str,\n    message: &crate::clients::GenericMessage,\n) -> bool {\n",
    );
    for (name, _, src) in &modules {
        if src.contains("pub async fn handle_unknown_slash") {
            code.push_str(&format!(
                "    if {name}::handle_unknown_slash(ctx, cmd, message).await {{\n        return true;\n    }}\n"
            ));
        }
    }
    code.push_str("    false\n}\n");

    fs::write(out_dir.join("commands_registry.rs"), code).expect("write commands_registry.rs");
}

fn generate_routes_registry(manifest_dir: &Path, out_dir: &Path) {
    let routes_dir = manifest_dir.join("src").join("server").join("routes");
    let modules = scan_rs_modules(&routes_dir, &["mod", "helpers"]);

    let mut code = String::new();
    for (name, path, _) in &modules {
        code.push_str(&format!(
            "#[path = {}]\npub mod {name};\n",
            path_literal(path)
        ));
    }

    code.push_str(
        "\npub fn register_routes(\n    mut router: axum::Router<crate::server::ServerState>,\n) -> axum::Router<crate::server::ServerState> {\n",
    );
    for (name, _, src) in &modules {
        if src.contains("pub const ROUTE:") && src.contains("pub fn method_router") {
            code.push_str(&format!(
                "    router = router.route({name}::ROUTE, {name}::method_router());\n"
            ));
        }
    }
    code.push_str("    router\n}\n");

    fs::write(out_dir.join("routes_registry.rs"), code).expect("write routes_registry.rs");
}

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    generate_commands_registry(&manifest_dir, &out_dir);
    generate_routes_registry(&manifest_dir, &out_dir);
}
