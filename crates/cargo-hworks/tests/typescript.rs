mod common;

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use cargo_hworks::typescript::generate;

const TSC: &[&str] = &[
    "--yes",
    "-p",
    "typescript@5",
    "tsc",
    "--strict",
    "--noEmit",
    "--target",
    "es2022",
    "--lib",
    "es2022,dom",
];

fn workspace(name: &str) -> PathBuf {
    let directory = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).unwrap();
    for (file, fixture) in [
        ("api.ts", include_str!("fixtures/api.json")),
        ("hostile.ts", include_str!("fixtures/hostile.json")),
        ("keys.ts", include_str!("fixtures/keys.json")),
        ("errors.ts", include_str!("fixtures/errors.json")),
    ] {
        let document = serde_json::from_str(fixture).unwrap();
        fs::write(directory.join(file), generate(&document).unwrap().code).unwrap();
    }
    directory
}

#[track_caller]
fn run(directory: &PathBuf, program: &str, arguments: &[&str]) -> String {
    let output = Command::new(program)
        .args(arguments)
        .current_dir(directory)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "{program} failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}

#[test]
#[ignore = "needs npm and fetches TypeScript"]
fn generated_files_pass_tsc() {
    let directory = workspace("tsc");
    for (file, content) in [
        ("usage.ts", include_str!("fixtures/usage.ts")),
        (
            "hostile-usage.ts",
            include_str!("fixtures/hostile-usage.ts"),
        ),
        ("keys-usage.ts", include_str!("fixtures/keys-usage.ts")),
        ("errors-usage.ts", include_str!("fixtures/errors-usage.ts")),
    ] {
        fs::write(directory.join(file), content).unwrap();
    }
    run(
        &directory,
        "npx",
        &[TSC, &["api.ts", "hostile.ts", "keys.ts", "errors.ts"]].concat(),
    );
    let strictest = [
        "--module",
        "esnext",
        "--moduleResolution",
        "bundler",
        "--allowImportingTsExtensions",
        "--erasableSyntaxOnly",
        "--verbatimModuleSyntax",
        "--exactOptionalPropertyTypes",
        "--noUnusedLocals",
        "--noUnusedParameters",
        "usage.ts",
        "hostile.ts",
        "hostile-usage.ts",
        "keys-usage.ts",
        "errors-usage.ts",
    ];
    run(&directory, "npx", &[TSC, &strictest[..]].concat());
}

#[test]
#[ignore = "needs npm and fetches TypeScript"]
fn schema_names_and_long_chains_pass_tsc() {
    let directory = workspace("tsc-names-chains");
    let mut schemas: serde_json::Map<_, _> = common::runtime_identifiers()
        .into_iter()
        .map(|name| (name, serde_json::json!({ "type": "string" })))
        .collect();
    let inherited = serde_json::json!({ "type": "object", "properties": {
        "toString": { "type": "string" }
    } });
    schemas.insert("Inherited".into(), inherited);
    let mut documents = common::chains(5000);
    documents.push(("names", common::responding_with(schemas)));
    for (name, document) in documents {
        let file = format!("{name}.ts");
        fs::write(directory.join(&file), generate(&document).unwrap().code).unwrap();
        run(&directory, "npx", &[TSC, &[file.as_str()]].concat());
    }
}

#[test]
#[ignore = "needs Node"]
fn generated_client_talks_to_a_server() {
    let directory = workspace("runtime");
    fs::write(
        directory.join("runtime.mjs"),
        include_str!("fixtures/runtime.mjs"),
    )
    .unwrap();
    assert_eq!(run(&directory, "node", &["runtime.mjs"]), "ok\n");
}
