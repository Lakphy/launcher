use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use launcher_protocol::{
    ClientMessage, DaemonInfo, DaemonReady, MAX_WIRE_MESSAGE_BYTES, PROTOCOL_VERSION, ServerMessage,
};
use ts_rs::{Config, TS};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let output = generated_output();
    let matrix_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/providers.md");
    let current = fs::read_to_string(&matrix_path)?;
    let (before, tail) = current
        .split_once("<!-- provider-matrix -->")
        .ok_or("missing provider table")?;
    let (_, after) = tail
        .split_once("<!-- /provider-matrix -->")
        .ok_or("missing end of provider table")?;
    let mut matrix = String::from(
        "| Provider | CLI | Access | Mid-turn | Fork | Models | Tier | Window | Computer Use | MCP |\n|---|---|---|---|---|---|---|---|---|---|\n",
    );
    let yes = |flag| if flag { "yes" } else { "no" };
    for k in launcher_protocol::model::ProviderKind::ALL {
        matrix.push_str(&format!(
            "| {} | `{}` | {} | {} | {} | {} | {} | {} | {} | {} |\n",
            k.display_name(),
            k.command(),
            if k.access_modes().len() == 1 {
                "Full only"
            } else {
                "selectable"
            },
            if k.supports_steering() {
                "steer"
            } else {
                "queue"
            },
            k.fork_strategy(),
            yes(k.supports_model_discovery()),
            yes(k.supports_service_tier()),
            yes(k.supports_context_selection()),
            yes(k.supports_computer_use()),
            yes(k.supports_mcp())
        ));
    }
    let rendered =
        format!("{before}<!-- provider-matrix -->\n{matrix}<!-- /provider-matrix -->{after}");
    if std::env::args().nth(1).as_deref() == Some("--check") {
        check_generated(&output)?;
        if rendered != current {
            return Err("docs/providers.md is out of date".into());
        }
        println!("TypeScript protocol bindings are current");
        return Ok(());
    }
    export_to(&output)?;
    if current != rendered {
        fs::write(matrix_path, rendered)?;
    }
    println!(
        "generated TypeScript protocol bindings in {}",
        output.display()
    );
    Ok(())
}

fn generated_output() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages/launcher-client/src/generated")
}

fn export_to(output: &Path) -> Result<(), Box<dyn std::error::Error>> {
    if output.exists() {
        fs::remove_dir_all(output)?;
    }
    fs::create_dir_all(output)?;

    let config = Config::new().with_out_dir(output).with_large_int("number");
    ClientMessage::export_all(&config)?;
    ServerMessage::export_all(&config)?;
    DaemonInfo::export_all(&config)?;
    DaemonReady::export_all(&config)?;
    strip_trailing_whitespace(output)?;
    let mut capabilities = serde_json::Map::new();
    for kind in launcher_protocol::model::ProviderKind::ALL {
        let key = serde_json::to_value(kind)?;
        capabilities.insert(
            key.as_str().unwrap().to_owned(),
            serde_json::json!({
                "accessModes":kind.access_modes(),
                "steer":kind.supports_steering(),
                "fork":kind.fork_strategy(),
                "modelDiscovery":kind.supports_model_discovery(),
                "serviceTier":kind.supports_service_tier(),
                "contextWindow":kind.supports_context_selection(),
                "computerUse":kind.supports_computer_use(),
                "mcp":kind.supports_mcp()
            }),
        );
    }
    let capabilities = serde_json::to_string_pretty(&capabilities)?;
    fs::write(
        output.join("constants.ts"),
        format!(
            "// Generated from launcher-protocol. Do not edit.\n\
             export const PROVIDER_CAPABILITIES = {capabilities} as const;\n\
             export const PROTOCOL_VERSION = {PROTOCOL_VERSION} as const;\n\
             export const MAX_WIRE_MESSAGE_BYTES = {MAX_WIRE_MESSAGE_BYTES} as const;\n"
        ),
    )?;
    write_index(output)?;
    Ok(())
}

fn strip_trailing_whitespace(root: &Path) -> std::io::Result<()> {
    fn visit(directory: &Path) -> std::io::Result<()> {
        for entry in fs::read_dir(directory)? {
            let path = entry?.path();
            if path.is_dir() {
                visit(&path)?;
            } else if path.extension().and_then(|extension| extension.to_str()) == Some("ts") {
                let source = fs::read_to_string(&path)?;
                let mut normalized = source
                    .lines()
                    .map(str::trim_end)
                    .collect::<Vec<_>>()
                    .join("\n");
                normalized.push('\n');
                fs::write(path, normalized)?;
            }
        }
        Ok(())
    }

    visit(root)
}

fn check_generated(expected: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let temporary = std::env::temp_dir().join(format!(
        "launcher-protocol-bindings-{}",
        uuid::Uuid::new_v4().simple()
    ));
    export_to(&temporary)?;
    let actual_files = read_tree(&temporary)?;
    let expected_files = read_tree(expected)?;
    fs::remove_dir_all(&temporary)?;
    if actual_files != expected_files {
        return Err("generated bindings are stale; run `bun run protocol:generate`".into());
    }
    Ok(())
}

fn read_tree(root: &Path) -> std::io::Result<BTreeMap<PathBuf, Vec<u8>>> {
    fn visit(
        root: &Path,
        directory: &Path,
        files: &mut BTreeMap<PathBuf, Vec<u8>>,
    ) -> std::io::Result<()> {
        for entry in fs::read_dir(directory)? {
            let path = entry?.path();
            if path.is_dir() {
                visit(root, &path, files)?;
            } else {
                files.insert(
                    path.strip_prefix(root).unwrap_or(&path).to_owned(),
                    fs::read(path)?,
                );
            }
        }
        Ok(())
    }

    let mut files = BTreeMap::new();
    visit(root, root, &mut files)?;
    Ok(files)
}

fn write_index(output: &Path) -> std::io::Result<()> {
    let mut modules = fs::read_dir(output)?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            (path.extension().and_then(|ext| ext.to_str()) == Some("ts"))
                .then(|| path.file_stem()?.to_str().map(str::to_owned))
                .flatten()
        })
        .filter(|module| module != "constants" && module != "index")
        .collect::<Vec<_>>();
    modules.sort();
    let type_exports = modules
        .into_iter()
        .map(|module| format!("export type {{ {module} }} from \"./{module}\";\n"))
        .collect::<String>();
    let contents = format!(
        "export {{ MAX_WIRE_MESSAGE_BYTES, PROTOCOL_VERSION, PROVIDER_CAPABILITIES }} from \"./constants\";\n\
         export type {{ JsonValue }} from \"./serde_json/JsonValue\";\n\
         {type_exports}"
    );
    fs::write(PathBuf::from(output).join("index.ts"), contents)
}
