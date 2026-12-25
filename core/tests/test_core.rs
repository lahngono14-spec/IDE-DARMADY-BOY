use darmady_core::*;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

fn mock_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut count = 0;
        for stream in listener.incoming() {
            let mut s = match stream { Ok(s) => s, Err(_) => continue };
            let mut buf = vec![0u8; 65536];
            let n = s.read(&mut buf).unwrap_or(0);
            let _ = n;
            count += 1;
            let body = if count == 1 {
                json!({"choices":[{"message":{"role":"assistant","content":"","tool_calls":[
                    {"id":"call1","type":"function","function":{"name":"write_file",
                     "arguments":"{\"path\":\"hasil.txt\",\"content\":\"halo dari agent\"}"}}
                ]}}]})
            } else {
                json!({"choices":[{"message":{"role":"assistant","content":"Selesai bolo, file ditulis."}}]})
            };
            let text = body.to_string();
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                               text.len(), text);
            let _ = s.write_all(resp.as_bytes());
        }
    });
    format!("http://{}/v1", addr)
}

#[test]
fn agent_loop_writes_file_via_tool() {
    let dir = std::env::temp_dir().join(format!("darmady-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let settings = Settings {
        base_url: mock_server(),
        model: "mock".into(),
        api_key: "test-key".into(),
        workspace: dir.to_string_lossy().into_owned(),
        approval_mode: "full_auto".into(),
        ..Settings::default()
    };
    let stop = Arc::new(AtomicBool::new(false));
    let executor = ToolExecutor::new(&settings.workspace, "full_auto", None, stop.clone(), 30);
    let events: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(vec![]));
    let ev = events.clone();
    let mut api = vec![json!({"role":"user","content":"tulis file hasil.txt"})];
    run_agent(&settings, &mut api, &executor, &|e| ev.lock().unwrap().push(e), &stop, "").unwrap();

    let written = std::fs::read_to_string(dir.join("hasil.txt")).unwrap();
    assert_eq!(written, "halo dari agent");
    let types: Vec<String> = events.lock().unwrap().iter()
        .map(|e| e["type"].as_str().unwrap_or("").to_string()).collect();
    assert!(types.contains(&"tool_start".to_string()), "events: {:?}", types);
    assert!(types.contains(&"tool_result".to_string()));
    assert!(types.contains(&"assistant".to_string()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn approval_reject_and_workspace_confinement() {
    let dir = std::env::temp_dir().join(format!("darmady-test2-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let deny: ApproveFn = Arc::new(|_, _| false);
    let executor = ToolExecutor::new(&dir.to_string_lossy(), "ask", Some(deny), stop.clone(), 30);
    let r = executor.execute("write_file", &json!({"path":"x.txt","content":"y"}));
    assert!(r.contains("Ditolak"), "{}", r);
    assert!(!dir.join("x.txt").exists());

    let executor2 = ToolExecutor::new(&dir.to_string_lossy(), "full_auto", None, stop, 30);
    let r2 = executor2.execute("read_file", &json!({"path":"../secret.txt"}));
    assert!(r2.contains("di luar workspace"), "{}", r2);
    let r3 = executor2.execute("run_command", &json!({"command":"echo halo"}));
    assert!(r3.contains("halo"), "{}", r3);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn settings_roundtrip_key_not_plain() {
    let dir = std::env::temp_dir().join(format!("darmady-test3-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("settings.json");
    let s = Settings { api_key: "test-api-key".into(), ..Settings::default() };
    s.save_to(&path).unwrap();
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(!raw.contains("RAHASIA"), "key tersimpan plain!");
    let loaded = Settings::load_from(&path);
    if cfg!(windows) {
        assert_eq!(loaded.api_key, "test-api-key");
    }
    // chat store roundtrip
    let cpath = dir.join("chats.json");
    let mut store = ChatStore::load_from(cpath.clone());
    let chat = store.new_chat();
    store.get_mut(&chat.id).unwrap().messages.push(json!({"role":"user","text":"halo"}));
    store.save();
    let store2 = ChatStore::load_from(cpath);
    assert_eq!(store2.chats.len(), 1);
    assert_eq!(store2.chats[0].messages[0]["text"], "halo");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn provider_profiles_migrate_switch_and_list_models() {
    // TANPA preset: default kosong, tidak ada provider bawaan
    let mut s = Settings::default();
    s.migrate_providers();
    assert_eq!(s.providers.len(), 0);
    assert_eq!(s.active().name, "");
    assert_eq!(s.base_url, "");
    assert_eq!(s.model, "");
    assert_eq!(s.search_url, "");
    // tambah manual provider pertama
    s.providers.push(Provider {
        name: "Manual".into(), base_url: "https://example.com/v1".into(),
        model: "model-manual".into(), api_key: "k1".into(),
    });
    // tambah provider lain + switch
    s.providers.push(Provider {
        name: "OpenRouter".into(),
        base_url: "https://openrouter.ai/api/v1".into(),
        model: "deepseek/deepseek-chat".into(),
        api_key: "k2".into(),
    });
    s.active_provider = 1;
    s.sync_legacy();
    assert_eq!(s.active().name, "OpenRouter");
    assert_eq!(s.model, "deepseek/deepseek-chat");
    // simpan: kedua key tidak plain
    let dir = std::env::temp_dir().join(format!("darmady-test4-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("settings.json");
    s.save_to(&path).unwrap();
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(!raw.contains("\"k1\"") && !raw.contains("\"k2\""), "key provider plain!");
    let loaded = Settings::load_from(&path);
    assert_eq!(loaded.providers.len(), 2);
    assert_eq!(loaded.active_provider, 1);
    let _ = std::fs::remove_dir_all(&dir);

    // list_models ke mock /models
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut st = match stream { Ok(s) => s, Err(_) => continue };
            let mut buf = [0u8; 4096];
            let _ = std::io::Read::read(&mut st, &mut buf);
            let body = r#"{"data":[{"id":"model-b"},{"id":"model-a"}]}"#;
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                               body.len(), body);
            let _ = std::io::Write::write_all(&mut st, resp.as_bytes());
        }
    });
    let models = list_models(&format!("http://{}/v1", addr), "k").unwrap();
    assert_eq!(models, vec!["model-a".to_string(), "model-b".to_string()]);
}

#[test]
fn skills_parse_store_toggle_and_prompt_injection() {
    // parse SKILL.md ber-frontmatter
    let md = "---\nname: Polos Team\ndescription: Aturan module Polos\n---\n# Polos\nJangan sentuh fitur fix.\n";
    let sk = parse_skill_md(md, "fallback");
    assert_eq!(sk.name, "Polos Team");
    assert_eq!(sk.description, "Aturan module Polos");
    assert!(sk.content.contains("Jangan sentuh fitur fix."));
    assert!(sk.enabled && !sk.builtin);
    // tanpa frontmatter: nama dari heading
    let sk2 = parse_skill_md("# Skill Saya\nIsi instruksi.\n", "x");
    assert_eq!(sk2.name, "Skill Saya");
    assert_eq!(sk2.description, "Isi instruksi.");

    // store: built-in ada, custom persist, toggle persist, built-in tak bisa dihapus
    let dir = std::env::temp_dir().join(format!("darmady-test5-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("skills.json");
    let mut store = SkillStore::load_from(path.clone());
    assert!(store.skills.is_empty(), "tanpa skill bawaan");
    let saved = store.upsert(sk.clone());
    let store2 = SkillStore::load_from(path);
    assert!(store2.skills.iter().any(|s| s.id == saved.id && s.name == "Polos Team"));
    // prompt hanya berisi skill aktif
    let prompt = store2.enabled_prompt();
    assert!(prompt.contains("Skill: Polos Team") && prompt.contains("Jangan sentuh fitur fix."));
    assert!(!prompt.contains("Skill: Coding"), "skill nonaktif ikut tersuntik: {}", prompt);

    // injeksi nyata ke system prompt API (mock menangkap body request)
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let captured: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let cap = captured.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut s = match stream { Ok(s) => s, Err(_) => continue };
            let mut data = Vec::new();
            let mut buf = vec![0u8; 65536];
            loop {
                let n = s.read(&mut buf).unwrap_or(0);
                if n == 0 { break; }
                data.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&data).into_owned();
                if let Some(pos) = text.find("\r\n\r\n") {
                    let want: usize = text[..pos].lines()
                        .find_map(|l| l.to_lowercase().strip_prefix("content-length:")
                            .and_then(|v| v.trim().parse().ok())).unwrap_or(0);
                    if data.len() >= pos + 4 + want { break; }
                }
            }
            *cap.lock().unwrap() = String::from_utf8_lossy(&data).into_owned();
            let body = json!({"choices":[{"message":{"role":"assistant","content":"OK"}}]}).to_string();
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                               body.len(), body);
            let _ = s.write_all(resp.as_bytes());
        }
    });
    let settings = Settings {
        base_url: format!("http://{}/v1", addr), model: "mock".into(),
        api_key: "k".into(), workspace: dir.to_string_lossy().into_owned(),
        approval_mode: "full_auto".into(), ..Settings::default()
    };
    let stop = Arc::new(AtomicBool::new(false));
    let executor = ToolExecutor::new(&settings.workspace, "full_auto", None, stop.clone(), 30);
    let mut api = vec![json!({"role":"user","content":"halo"})];
    run_agent(&settings, &mut api, &executor, &|_| {}, &stop, &prompt).unwrap();
    let body = captured.lock().unwrap().clone();
    assert!(body.contains("Skills aktif") && body.contains("Jangan sentuh fitur fix."),
            "skill tidak tersuntik ke API: {}", body);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn explorer_tree_search_preview_and_confinement() {
    let dir = std::env::temp_dir().join(format!("darmady-test6-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src/nested")).unwrap();
    std::fs::create_dir_all(dir.join("node_modules/pkg")).unwrap();
    std::fs::write(dir.join("README.md"), "# Halo\nbaris dua\n").unwrap();
    std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(dir.join("src/nested/Config.json"), "{}\n").unwrap();
    std::fs::write(dir.join("node_modules/pkg/hidden-main.rs"), "x").unwrap();
    std::fs::write(dir.join("logo.png"), [0x89u8, b'P', b'N', b'G', 0, 1, 2]).unwrap();
    std::fs::write(dir.join("data.bin"), [1u8, 0, 2, 0, 3]).unwrap();

    // root: folder dulu lalu file, hitungan benar
    let root = explorer_list(&dir, "").unwrap();
    assert_eq!(root["dirs"], 2);
    assert_eq!(root["files"], 3);
    let names: Vec<&str> = root["entries"].as_array().unwrap()
        .iter().map(|e| e["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["node_modules", "src", "data.bin", "logo.png", "README.md"]);
    // subfolder lazy
    let src = explorer_list(&dir, "src").unwrap();
    let src_names: Vec<&str> = src["entries"].as_array().unwrap()
        .iter().map(|e| e["name"].as_str().unwrap()).collect();
    assert_eq!(src_names, vec!["nested", "main.rs"]);
    assert_eq!(src["entries"][1]["path"], "src/main.rs");
    assert_eq!(src["entries"][1]["ext"], "rs");

    // search nama rekursif, node_modules dilewati, case-insensitive
    let found = explorer_search(&dir, "MAIN").unwrap();
    let paths: Vec<&str> = found["results"].as_array().unwrap()
        .iter().map(|e| e["path"].as_str().unwrap()).collect();
    assert_eq!(paths, vec!["src/main.rs"]);
    let found2 = explorer_search(&dir, "config").unwrap();
    assert_eq!(found2["results"][0]["path"], "src/nested/Config.json");

    // preview teks / gambar / biner
    let text = explorer_read(&dir, "README.md").unwrap();
    assert_eq!(text["kind"], "text");
    assert!(text["content"].as_str().unwrap().contains("# Halo"));
    assert_eq!(text["lines"], 2);
    let img = explorer_read(&dir, "logo.png").unwrap();
    assert_eq!(img["kind"], "image");
    assert!(img["data_url"].as_str().unwrap().starts_with("data:image/png;base64,"));
    let bin = explorer_read(&dir, "data.bin").unwrap();
    assert_eq!(bin["kind"], "binary");

    // kurungan workspace: keluar ditolak di semua jalur
    assert!(explorer_list(&dir, "..").is_err());
    assert!(explorer_read(&dir, "../secret.txt").is_err());
    assert!(resolve_in_workspace(&dir, "/etc/passwd").is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn web_search_and_read_page_via_search_mock() {
    use std::io::{Read as _, Write as _};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut s = match stream { Ok(s) => s, Err(_) => continue };
            let mut buf = vec![0u8; 65536];
            let n = s.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            assert!(req.contains("Authorization: Bearer token-tes"), "token tidak terkirim: {}", req);
            let body = if req.contains("/search") {
                json!({"results":[{"title":"Example News","url":"https://example.com/news","content":"Isi berita"}]}).to_string()
            } else {
                json!({"title":"Judul Halaman","markdown":"# Halo dunia"}).to_string()
            };
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                               body.len(), body);
            let _ = s.write_all(resp.as_bytes());
        }
    });
    let dir = std::env::temp_dir();
    let stop = Arc::new(AtomicBool::new(false));
    let mut executor = ToolExecutor::new(&dir.to_string_lossy(), "full_auto", None, stop, 30);
    executor.search_url = format!("http://{}", addr);
    // tanpa token: error jelas, bukan diam
    let out = executor.execute("web_search", &json!({"query":"gojek"}));
    assert!(out.contains("Web search belum tersedia"), "{}", out);
    executor.search_token = "token-tes".into();
    let out = executor.execute("web_search", &json!({"query":"gojek","max_results":3}));
    assert!(out.contains("Example News") && out.contains("https://example.com/news"), "{}", out);
    let out = executor.execute("read_page", &json!({"url":"https://example.com/news"}));
    assert!(out.contains("Halo dunia") && out.contains("Judul Halaman"), "{}", out);
    // settings: token tidak plain di disk
    let settings = Settings { search_token: "token-tes".into(), ..Settings::default() };
    let path = std::env::temp_dir().join(format!("darmady-search-{}.json", std::process::id()));
    settings.save_to(&path).unwrap();
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(!raw.contains("token-tes"), "token plain di disk!");
    let loaded = Settings::load_from(&path);
    assert_eq!(loaded.search_token, "token-tes");
    assert_eq!(loaded.search_url, "");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn compact_750k_default_manual_and_auto() {
    // default threshold 750K, settings lama tanpa field ini tetap terbaca
    assert_eq!(Settings::default().compact_threshold_tokens, 750_000);
    let old: Settings = serde_json::from_str(r#"{"model":"x"}"#).unwrap();
    assert_eq!(old.compact_threshold_tokens, 750_000);

    // mock provider: semua request dibalas ringkasan / jawaban akhir
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut s = match stream { Ok(s) => s, Err(_) => continue };
            let mut data = Vec::new();
            let mut buf = vec![0u8; 65536];
            loop {
                let n = s.read(&mut buf).unwrap_or(0);
                if n == 0 { break; }
                data.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&data).into_owned();
                if let Some(pos) = text.find("\r\n\r\n") {
                    let want: usize = text[..pos].lines()
                        .find_map(|l| l.to_lowercase().strip_prefix("content-length:")
                            .and_then(|v| v.trim().parse().ok())).unwrap_or(0);
                    if data.len() >= pos + 4 + want { break; }
                }
            }
            let req = String::from_utf8_lossy(&data).into_owned();
            let content = if req.contains("peringkas konteks") {
                "RINGKASAN: keputusan penting + file hasil.txt selesai."
            } else { "Jawaban akhir sesudah compact." };
            let body = json!({"choices":[{"message":{"role":"assistant","content":content}}],
                              "usage":{"prompt_tokens":1234}}).to_string();
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                               body.len(), body);
            let _ = s.write_all(resp.as_bytes());
        }
    });
    let dir = std::env::temp_dir().join(format!("darmady-compact-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let settings = Settings {
        base_url: format!("http://{}/v1", addr), model: "mock".into(),
        api_key: "k".into(), workspace: dir.to_string_lossy().into_owned(),
        approval_mode: "full_auto".into(), compact_threshold_tokens: 2_000,
        ..Settings::default()
    };

    // riwayat panjang: 20 pesan besar + ekor tool yatim di batas
    let big = "x".repeat(4_000);
    let mut api: Vec<Value> = (0..20).map(|i| json!({
        "role": if i % 2 == 0 { "user" } else { "assistant" },
        "content": format!("pesan {} {}", i, big),
    })).collect();
    api.push(json!({"role":"user","content":"tugas terakhir bolo"}));
    let before = estimate_tokens_messages(&api);
    assert!(before > 2_000);

    // di bawah threshold tanpa force = tidak compact (threshold besar)
    let mut small = vec![json!({"role":"user","content":"halo"})];
    assert!(compact_api_messages(&settings, &mut small, false).unwrap().is_none());

    // manual /compact (force): lama diringkas, ekor terbaru utuh
    let info = compact_api_messages(&settings, &mut api, true).unwrap().unwrap();
    assert_eq!(info["type"], "compact");
    assert!(info["removed"].as_u64().unwrap() > 0);
    assert!(api[0]["content"].as_str().unwrap().contains("Ringkasan konteks hasil compact"));
    assert!(api[0]["content"].as_str().unwrap().contains("RINGKASAN"));
    assert_eq!(api.last().unwrap()["content"], "tugas terakhir bolo");
    assert!(estimate_tokens_messages(&api) < before);

    // auto: run_agent dengan konteks melewati threshold -> event compact lalu jawaban
    let mut api2: Vec<Value> = (0..20).map(|i| json!({
        "role": if i % 2 == 0 { "user" } else { "assistant" },
        "content": format!("lama {} {}", i, big),
    })).collect();
    api2.push(json!({"role":"user","content":"lanjut bolo"}));
    let stop = Arc::new(AtomicBool::new(false));
    let executor = ToolExecutor::new(&settings.workspace, "full_auto", None, stop.clone(), 30);
    let events: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(vec![]));
    let ev = events.clone();
    run_agent(&settings, &mut api2, &executor, &|e| ev.lock().unwrap().push(e), &stop, "").unwrap();
    let types: Vec<String> = events.lock().unwrap().iter()
        .map(|e| e["type"].as_str().unwrap_or("").to_string()).collect();
    assert!(types.contains(&"compact".to_string()), "events: {:?}", types);
    assert!(types.contains(&"assistant".to_string()));
    assert!(api2[0]["content"].as_str().unwrap().contains("Ringkasan konteks"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn parse_chat_body_sse_anthropic_and_plain_error() {
    // SSE OpenAI delta (kasus anthropic-compatible via provider)
    let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"Ha\"}}]}\n\n\
               data: {\"choices\":[{\"delta\":{\"content\":\"lo bolo\"}}],\"usage\":{\"prompt_tokens\":2334}}\n\n\
               data: [DONE]\n";
    let v = parse_chat_body(sse).unwrap();
    assert_eq!(v["choices"][0]["message"]["content"], "Halo bolo");
    assert_eq!(v["usage"]["prompt_tokens"], 2334);

    // SSE tool_calls terpotong-potong
    let sse_tool = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"read_\",\"arguments\":\"{\\\"pa\"}}]}}]}\n\
                    data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"file\",\"arguments\":\"th\\\":\\\"a.txt\\\"}\"}}]}}]}\n\
                    data: [DONE]\n";
    let v = parse_chat_body(sse_tool).unwrap();
    assert_eq!(v["choices"][0]["message"]["tool_calls"][0]["function"]["name"], "read_file");
    assert_eq!(v["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"], "{\"path\":\"a.txt\"}");

    // JSON Anthropic
    let v = parse_chat_body(r#"{"content":[{"type":"text","text":"halo"}],"usage":{"input_tokens":10,"output_tokens":2}}"#).unwrap();
    assert_eq!(v["choices"][0]["message"]["content"], "halo");
    assert_eq!(v["usage"]["prompt_tokens"], 10);

    // plain text / kosong: error berisi body asli, bukan "expected value"
    let e = parse_chat_body("Service Unavailable").unwrap_err();
    assert!(e.contains("Service Unavailable") && !e.contains("expected value"));
    assert!(parse_chat_body("").unwrap_err().contains("kosong"));
}

#[test]
fn explorer_context_menu_ops_rename_create_delete_confined() {
    let dir = std::env::temp_dir().join(format!("darmady-test-ctx-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("lama/sub")).unwrap();
    std::fs::write(dir.join("lama/sub/isi.txt"), "x").unwrap();

    // create file + folder
    let f = explorer_create(&dir, "lama", "baru.txt", false).unwrap();
    assert_eq!(f["path"], "lama/baru.txt");
    assert!(dir.join("lama/baru.txt").is_file());
    let d = explorer_create(&dir, "", "folder-baru", true).unwrap();
    assert_eq!(d["path"], "folder-baru");
    assert!(explorer_create(&dir, "", "folder-baru", true).is_err()); // nama dipakai
    assert!(explorer_create(&dir, "", "../kabur.txt", false).is_err());
    assert!(explorer_create(&dir, "../luar", "x.txt", false).is_err());

    // rename file + folder, target bentrok ditolak
    let r = explorer_rename(&dir, "lama/baru.txt", "diganti.txt").unwrap();
    assert_eq!(r["path"], "lama/diganti.txt");
    assert!(explorer_rename(&dir, "lama/diganti.txt", "sub").is_err());
    assert!(explorer_rename(&dir, "lama/diganti.txt", "../kabur.txt").is_err());
    let r2 = explorer_rename(&dir, "lama", "anyar").unwrap();
    assert_eq!(r2["path"], "anyar");
    assert!(dir.join("anyar/sub/isi.txt").is_file());

    // delete file + folder rekursif; root & luar workspace ditolak
    explorer_delete(&dir, "anyar/diganti.txt").unwrap();
    assert!(!dir.join("anyar/diganti.txt").exists());
    explorer_delete(&dir, "anyar").unwrap();
    assert!(!dir.join("anyar").exists());
    assert!(explorer_delete(&dir, "").is_err());
    assert!(explorer_delete(&dir, ".").is_err());
    assert!(explorer_delete(&dir, "..").is_err());
    assert!(explorer_rename(&dir, ".", "root-baru").is_err());
    assert!(dir.is_dir());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stop_cancels_http_and_command_immediately() {
    // server mock lambat: respons baru datang 10 detik kemudian
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut s = match stream { Ok(s) => s, Err(_) => continue };
            let mut buf = vec![0u8; 65536];
            let _ = s.read(&mut buf);
            std::thread::sleep(std::time::Duration::from_secs(10));
            let body = json!({"choices":[{"message":{"role":"assistant","content":"telat"}}]}).to_string();
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                               body.len(), body);
            let _ = s.write_all(resp.as_bytes());
        }
    });
    let dir = std::env::temp_dir().join(format!("darmady-test-stop-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let settings = Settings {
        base_url: format!("http://{}/v1", addr),
        model: "mock".into(),
        api_key: "test".into(),
        workspace: dir.to_string_lossy().into_owned(),
        approval_mode: "full_auto".into(),
        ..Settings::default()
    };
    let stop = Arc::new(AtomicBool::new(false));
    let executor = ToolExecutor::new(&settings.workspace, "full_auto", None, stop.clone(), 30);
    let events: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(vec![]));
    let ev = events.clone();
    let stop2 = stop.clone();
    let t0 = std::time::Instant::now();
    let handle = std::thread::spawn(move || {
        let mut api = vec![json!({"role":"user","content":"halo"})];
        let r = run_agent(&settings, &mut api, &executor,
                          &|e| ev.lock().unwrap().push(e), &stop2, "");
        (r, api)
    });
    std::thread::sleep(std::time::Duration::from_millis(400));
    stop.store(true, std::sync::atomic::Ordering::SeqCst); // tekan Stop
    let (result, api) = handle.join().unwrap();
    let elapsed = t0.elapsed();
    assert!(result.is_ok(), "stop harus Ok, bukan error: {:?}", result);
    assert!(elapsed < std::time::Duration::from_secs(3),
            "Stop harus langsung, bukan nunggu HTTP: {:?}", elapsed);
    // history konsisten: hanya pesan user, tidak ada assistant telat
    assert_eq!(api.len(), 1, "api: {:?}", api);
    let types: Vec<String> = events.lock().unwrap().iter()
        .map(|e| e["type"].as_str().unwrap_or("").to_string()).collect();
    assert!(!types.contains(&"assistant".to_string()), "events: {:?}", types);

    // perintah panjang juga langsung mati saat Stop
    let stop3 = Arc::new(AtomicBool::new(false));
    let executor3 = ToolExecutor::new(&dir.to_string_lossy(), "full_auto", None, stop3.clone(), 60);
    let cmd = if cfg!(windows) { "Start-Sleep -Seconds 30" } else { "sleep 30" };
    let t1 = std::time::Instant::now();
    let handle3 = std::thread::spawn(move || {
        executor3.execute("run_command", &json!({"command": cmd}))
    });
    std::thread::sleep(std::time::Duration::from_millis(400));
    stop3.store(true, std::sync::atomic::Ordering::SeqCst);
    let out = handle3.join().unwrap();
    assert!(t1.elapsed() < std::time::Duration::from_secs(5),
            "perintah harus langsung mati: {:?}", t1.elapsed());
    assert!(out.contains("dihentikan"), "{}", out);
    let _ = std::fs::remove_dir_all(&dir);
}

fn read_http_request(s: &mut std::net::TcpStream) -> String {
    let mut data = Vec::new();
    let mut buf = vec![0u8; 65536];
    loop {
        let n = s.read(&mut buf).unwrap_or(0);
        if n == 0 { break; }
        data.extend_from_slice(&buf[..n]);
        let text = String::from_utf8_lossy(&data).into_owned();
        if let Some(pos) = text.find("\r\n\r\n") {
            let len: usize = text[..pos].lines()
                .find_map(|l| l.to_lowercase().strip_prefix("content-length:")
                    .and_then(|v| v.trim().parse().ok()))
                .unwrap_or(0);
            if text.len() >= pos + 4 + len { return text; }
        }
    }
    String::from_utf8_lossy(&data).into_owned()
}

#[test]
fn streaming_delta_retry_and_idle_timeout() {
    // 1) SSE streaming: delta event berurutan, isi utuh, payload stream:true
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut s = match stream { Ok(s) => s, Err(_) => continue };
            let req = read_http_request(&mut s);
            assert!(req.contains("\"stream\":true"), "payload harus stream:true: {}", req);
            let body = "data: {\"choices\":[{\"delta\":{\"content\":\"Halo \"}}]}\n\n\
                        data: {\"choices\":[{\"delta\":{\"content\":\"bolo\"}}]}\n\n\
                        data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2}}\n\n\
                        data: [DONE]\n\n";
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                               body.len(), body);
            let _ = s.write_all(resp.as_bytes());
        }
    });
    let settings = Settings { base_url: format!("http://{}/v1", addr), model: "mock".into(),
        api_key: "x".into(), ..Settings::default() };
    let stop = Arc::new(AtomicBool::new(false));
    let events: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(vec![]));
    let ev = events.clone();
    let v = api_chat_streaming(&settings, &[json!({"role":"user","content":"halo"})], false,
        &stop, &|e| ev.lock().unwrap().push(e)).unwrap();
    assert_eq!(v["choices"][0]["message"]["content"], "Halo bolo");
    let deltas: Vec<String> = events.lock().unwrap().iter()
        .filter(|e| e["type"] == "delta")
        .map(|e| e["text"].as_str().unwrap().to_string()).collect();
    assert_eq!(deltas, vec!["Halo ".to_string(), "bolo".to_string()]);
    let statuses: Vec<String> = events.lock().unwrap().iter()
        .filter(|e| e["type"] == "status")
        .map(|e| e["text"].as_str().unwrap().to_string()).collect();
    assert!(statuses.iter().any(|t| t.contains("Menunggu provider")), "{:?}", statuses);
    assert!(statuses.iter().any(|t| t.contains("Menerima stream")), "{:?}", statuses);

    // 2) 503 sekali lalu sukses: retry otomatis
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut count = 0;
        for stream in listener.incoming() {
            let mut s = match stream { Ok(s) => s, Err(_) => continue };
            let _ = read_http_request(&mut s);
            count += 1;
            if count == 1 {
                let body = "{\"error\":{\"message\":\"upstream timeout\"}}";
                let resp = format!("HTTP/1.1 503 Service Unavailable\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                   body.len(), body);
                let _ = s.write_all(resp.as_bytes());
            } else {
                let body = "data: {\"choices\":[{\"delta\":{\"content\":\"pulih\"}}]}\n\ndata: [DONE]\n\n";
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                   body.len(), body);
                let _ = s.write_all(resp.as_bytes());
            }
        }
    });
    let settings = Settings { base_url: format!("http://{}/v1", addr), model: "mock".into(),
        api_key: "x".into(), ..Settings::default() };
    let v = api_chat_streaming(&settings, &[json!({"role":"user","content":"halo"})], false,
        &stop, &|_| {}).unwrap();
    assert_eq!(v["choices"][0]["message"]["content"], "pulih");

    // 3) provider diam: timeout jelas, bukan Berpikir tanpa akhir
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut s = match stream { Ok(s) => s, Err(_) => continue };
            let _ = read_http_request(&mut s);
            std::thread::sleep(std::time::Duration::from_secs(30));
        }
    });
    let settings = Settings { base_url: format!("http://{}/v1", addr), model: "mock".into(),
        api_key: "x".into(), ..Settings::default() };
    let started = std::time::Instant::now();
    let e = api_chat_streaming_timeout(&settings, &[json!({"role":"user","content":"halo"})], false,
        &stop, &|_| {}, std::time::Duration::from_millis(600)).unwrap_err();
    assert!(e.contains("Timeout") && e.contains("Kirim ulang"), "{}", e);
    // 2 attempt (retry sekali) + jeda 2 detik, tetap jauh di bawah 30 detik
    assert!(started.elapsed() < std::time::Duration::from_secs(10), "{:?}", started.elapsed());
}

#[test]
fn speed_payload_bounded_huge_tool_output() {
    // 1) satu hasil tool raksasa (dump smali 300K karakter) -> ke model terbatas,
    //    kepala+ekor+penanda tetap ada
    let huge = format!("AWAL{}\nAKHIR exit_code=0", "x".repeat(300_000));
    let capped = model_tool_result(&huge);
    assert!(capped.chars().count() <= MODEL_TOOL_RESULT_MAX_CHARS,
        "capped {} chars", capped.chars().count());
    assert!(capped.starts_with("AWAL"));
    assert!(capped.contains("AKHIR exit_code=0"));
    assert!(capped.contains("dipotong dari tengah"));

    // 2) riwayat gemuk ala sesi Sean: 20 hasil tool @20K + argumen write_file
    //    raksasa = >400K karakter (~100K token) sebelum dipangkas
    let mut history = vec![json!({"role":"user","content":"perbaiki gate"})];
    for i in 0..20 {
        history.push(json!({"role":"assistant","content":"",
            "tool_calls":[{"id":format!("c{}", i),"type":"function",
                "function":{"name":"write_file",
                    "arguments": format!("{{\"path\":\"a.smali\",\"content\":\"{}\"}}", "y".repeat(20_000))}}]}));
        history.push(json!({"role":"tool","tool_call_id":format!("c{}", i),
            "content": "z".repeat(20_000)}));
    }
    history.push(json!({"role":"user","content":"ayo lanjutkan"}));
    let before: usize = history.iter()
        .map(|m| m.to_string().chars().count()).sum();
    let pruned = prune_history_for_request(&history);
    let after: usize = pruned.iter()
        .map(|m| m.to_string().chars().count()).sum();
    assert_eq!(pruned.len(), history.len(), "tidak ada pesan dibuang (pairing utuh)");
    assert!(after <= REQUEST_HISTORY_MAX_CHARS + 20_000,
        "payload sesudah pangkas {} chars (sebelum {})", after, before);
    assert!(after * 3 < before, "harus jauh lebih ramping: {} -> {}", before, after);
    // pesan user terakhir utuh
    assert_eq!(pruned.last().unwrap()["content"].as_str().unwrap(), "ayo lanjutkan");
    // riwayat asli tidak diubah
    assert_eq!(history[2]["content"].as_str().unwrap().chars().count(), 20_000);
}

#[test]
fn prompt_cache_payload_structure() {
    let mut settings = Settings::default();
    settings.providers = vec![Provider {
        name: "Provider A".into(),
        base_url: "https://provider-a.example.com/v1".into(),
        model: "tes1/deepseek-v4.1-flash-1017".into(),
        api_key: "x".into(),
    }];
    settings.active_provider = 0;
    let msgs = vec![
        serde_json::json!({"role":"system","content":"sys stabil"}),
        serde_json::json!({"role":"user","content":"lama"}),
        serde_json::json!({"role":"assistant","content":"jawab lama"}),
        serde_json::json!({"role":"user","content":"baru"}),
    ];
    let p = build_chat_payload(&settings, &msgs, true, true, true);
    // breakpoint: system, pesan sebelum terakhir, tool terakhir
    assert_eq!(p["messages"][0]["cache_control"]["type"], "ephemeral");
    assert_eq!(p["messages"][2]["cache_control"]["type"], "ephemeral");
    assert!(p["messages"][3].get("cache_control").is_none(), "pesan terakhir tidak di-cache");
    let tools = p["tools"].as_array().unwrap();
    assert_eq!(tools.last().unwrap()["cache_control"]["type"], "ephemeral");
    assert_eq!(p["stream"], true);
    // tanpa cache: bersih total
    let p2 = build_chat_payload(&settings, &msgs, true, false, false);
    assert!(p2["messages"][0].get("cache_control").is_none());
    assert!(p2["tools"].as_array().unwrap().last().unwrap().get("cache_control").is_none());
}

#[test]
fn adb_logcat_args_parse_and_max_steps() {
    // parse adb devices -l
    let out = "List of devices attached\nR5CX123ABC\tdevice product:panther model:Pixel_7 device:panther transport_id:1\n192.168.1.5:5555\tunauthorized transport_id:2\n\n";
    let devs = parse_adb_devices(out);
    assert_eq!(devs.len(), 2);
    assert_eq!(devs[0]["serial"], "R5CX123ABC");
    assert_eq!(devs[0]["state"], "device");
    assert_eq!(devs[0]["model"], "Pixel 7");
    assert_eq!(devs[1]["state"], "unauthorized");
    assert!(parse_adb_devices("List of devices attached\n\n").is_empty());

    // snapshot: serial + package PID + tag/level
    let args = build_logcat_args("R5CX123ABC", Some(300), true, "PolosTeam", "w", Some("4242")).unwrap();
    assert_eq!(args, vec!["-s", "R5CX123ABC", "logcat", "-v", "threadtime",
        "-d", "-T", "300", "--pid=4242", "PolosTeam:W", "*:S"]);
    // live stream: level saja, tanpa -d/-T
    let live = build_logcat_args("", None, false, "", "E", None).unwrap();
    assert_eq!(live, vec!["logcat", "-v", "threadtime", "*:E"]);
    // tanpa filter sama sekali
    let plain = build_logcat_args("", Some(50), true, "", "", None).unwrap();
    assert_eq!(plain, vec!["logcat", "-v", "threadtime", "-d", "-T", "50"]);
    // validasi
    assert!(build_logcat_args("", None, false, "", "X", None).is_err());
    assert!(build_logcat_args("a b;rm", None, false, "", "", None).is_err());
    assert!(validate_adb_token("com.gojek.partner", "package").is_ok());
    assert!(validate_adb_token("com.gojek; rm -rf", "package").is_err());
    // filter teks
    assert!(logcat_line_matches("12-23 E AndroidRuntime: FATAL EXCEPTION", "fatal"));
    assert!(!logcat_line_matches("12-23 I ActivityManager: ok", "fatal"));
    assert!(logcat_line_matches("apa saja", ""));
    // tool terdaftar untuk model
    let defs = tool_defs().to_string();
    assert!(defs.contains("adb_devices") && defs.contains("adb_logcat"));

    // TANPA batas langkah: default 0, nilai lama apa pun diabaikan
    assert_eq!(Settings::default().max_steps, 0);
    let dir = std::env::temp_dir().join(format!("darmady-test-adb-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("settings.json");
    std::fs::write(&path, r#"{"max_steps":25}"#).unwrap();
    assert_eq!(Settings::load_from(&path).max_steps, 0, "batas lama 25 dihapus");
    std::fs::write(&path, r#"{"max_steps":0}"#).unwrap();
    assert_eq!(Settings::load_from(&path).max_steps, 0, "0 = tanpa batas dipertahankan");
    std::fs::write(&path, r#"{"max_steps":77}"#).unwrap();
    assert_eq!(Settings::load_from(&path).max_steps, 0, "tidak ada batas langkah sama sekali");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tool_calls_tanpa_index_dan_riwayat_korup_sembuh() {
    // Pola provider/DeepSeek anthropic-compatible: delta tool_calls TANPA
    // index, nama utuh di chunk pertama, argumen menyusul di chunk tanpa
    // nama. Dulu chunk argumen jadi entri baru ber-nama kosong ->
    // HTTP 400 messages[266].tool_calls[0].function.name missing.
    let sse = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"c1\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"\"}}]}}]}\n\n\
               data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"function\":{\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n\
               data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"function\":{\"arguments\":\"\\\"a.txt\\\"}\"}}]}}]}\n\n\
               data: [DONE]\n";
    let v = parse_chat_body(sse).unwrap();
    let calls = v["choices"][0]["message"]["tool_calls"].as_array().unwrap();
    assert_eq!(calls.len(), 1, "chunk argumen bukan call baru: {}", v);
    assert_eq!(calls[0]["function"]["name"], "read_file");
    assert_eq!(calls[0]["function"]["arguments"], "{\"path\":\"a.txt\"}");
    assert_eq!(calls[0]["id"], "c1");

    // nama utuh diulang provider tidak didobelkan
    let sse2 = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c2\",\"function\":{\"name\":\"list_dir\",\"arguments\":\"{}\"}}]}}]}\n\n\
                data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"list_dir\",\"arguments\":\"\"}}]}}]}\n\n\
                data: [DONE]\n";
    let v = parse_chat_body(sse2).unwrap();
    assert_eq!(v["choices"][0]["message"]["tool_calls"][0]["function"]["name"], "list_dir");

    // Anthropic SSE tool_use + partial_json
    let sse3 = "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"search_files\",\"input\":{}}}\n\n\
                data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"query\\\":\\\"x\\\"}\"}}\n\n\
                data: [DONE]\n";
    let v = parse_chat_body(sse3).unwrap();
    assert_eq!(v["choices"][0]["message"]["tool_calls"][0]["function"]["name"], "search_files");
    assert_eq!(v["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"], "{\"query\":\"x\"}");

    // riwayat lama korup: nama kosong, index sisa, hasil yatim, call tanpa hasil
    let history = vec![
        json!({"role":"user","content":"gas"}),
        json!({"role":"assistant","content":"","tool_calls":[
            {"index":0,"id":"ok1","type":"function","function":{"name":"read_file","arguments":{"path":"a.txt"}}},
            {"index":1,"id":"bad1","type":"function","function":{"name":"","arguments":"{}"}},
            {"id":"nohasil","type":"function","function":{"name":"list_dir","arguments":"{}"}}
        ]}),
        json!({"role":"tool","tool_call_id":"ok1","content":"isi"}),
        json!({"role":"tool","tool_call_id":"bad1","content":"hasil yatim"}),
        json!({"role":"assistant","content":"lanjut"}),
    ];
    let clean = sanitize_history(&history);
    let s = serde_json::to_string(&clean).unwrap();
    assert!(!s.contains("\"name\":\"\""), "nama kosong harus hilang: {}", s);
    assert!(!s.contains("\"index\""), "index sisa delta harus hilang: {}", s);
    assert!(!s.contains("nohasil"), "call tanpa hasil harus hilang: {}", s);
    assert!(s.contains("hasil yatim"), "info hasil yatim dipertahankan sbg user");
    assert_eq!(clean[1]["tool_calls"].as_array().unwrap().len(), 1);
    assert_eq!(clean[1]["tool_calls"][0]["function"]["arguments"], "{\"path\":\"a.txt\"}");
    assert_eq!(clean[2]["role"], "tool");
    assert_eq!(clean[3]["role"], "user");
    // prune (jalur kirim request) juga bersih
    let pruned = prune_history_for_request(&history);
    assert!(!serde_json::to_string(&pruned).unwrap().contains("\"name\":\"\""));
}
