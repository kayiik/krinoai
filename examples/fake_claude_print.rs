//! Offline contract fixture. No network calls, shell, credential lookup, or provider SDK.
use std::{env, io::Read};

fn main() {
    let args: Vec<_> = env::args().skip(1).collect();
    let flags = ["--print","--bare","--output-format","json","--no-session-persistence",
        "--tools","","--strict-mcp-config","--mcp-config",r#"{"mcpServers":{}}"#,
        "--disable-slash-commands","--model","fixture-model","--"];
    assert_eq!(args.len(), flags.len()+1);
    assert_eq!(args[..flags.len()], flags);
    assert_eq!(std::io::stdin().read(&mut [0u8]).unwrap(),0);
    assert_eq!(std::fs::read_dir(".").unwrap().count(),0);
    let profile = std::path::PathBuf::from(env::var_os("CLAUDE_CONFIG_DIR").unwrap());
    assert!(profile.is_absolute() && profile != env::current_dir().unwrap());
    assert_eq!(std::fs::read_dir(profile).unwrap().count(),0);
    assert!(!env::vars_os().any(|(k,_)| matches!(k.to_str(),Some("ANTHROPIC_API_KEY" | "KRINO_OPENCODE_PASSWORD" | "NODE_OPTIONS"))));
    let prompt = args.last().unwrap();
    if prompt == "wait" { std::thread::sleep(std::time::Duration::from_secs(30)); }
    assert!(matches!(prompt.as_str(), "--a literal prompt" | "negative" | "nonzero" | "refused" | "denied" | "wait"));
    let reason = if prompt=="refused" {"refusal"} else {"end_turn"};
    let denials = if prompt=="denied" {r#"["denied"]"#} else {"[]"};
    println!(r#"{{"type":"result","subtype":"success","is_error":{},"stop_reason":"{reason}","permission_denials":{denials},"result":"{prompt}"}}"#, prompt=="negative");
    if prompt=="nonzero" { std::process::exit(7); }
}
