use darmady_core::{adb_capture, app_data_dir, adb_package_pid, build_logcat_args, compact_api_messages_cancellable,
                   estimate_tokens_messages, explorer_create, explorer_delete, explorer_list, explorer_read,
                   find_adb, hide_child_window, kill_process_tree, parse_adb_devices,
                   explorer_rename, explorer_search, list_models, parse_skill_md, resolve_in_workspace, run_agent,
                   validate_adb_token, ADB_NOT_FOUND,
                   ChatStore, Provider, Settings, Skill, SkillStore, ToolExecutor};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{Emitter, Manager, State};

struct AppState {
    settings: Mutex<Settings>,
    store: Mutex<ChatStore>,
    running: Mutex<Option<(u64, Arc<AtomicBool>)>>,
    run_gen: Mutex<u64>,
    executor: Mutex<Option<Arc<ToolExecutor>>>,
    approvals: Mutex<HashMap<String, std::sync::mpsc::Sender<bool>>>,
    skills: Mutex<SkillStore>,
    logcat: Mutex<Option<LogcatSession>>,
}

/// Sesi logcat live dari panel UI: pid proses adb + flag stop.
struct LogcatSession {
    pid: u32,
    stop: Arc<AtomicBool>,
}

fn settings_public(s: &Settings) -> Value {
    let active = s.active();
    json!({
        "providers": s.providers.iter().map(|p| json!({
            "name": p.name, "base_url": p.base_url, "model": p.model,
            "api_key_set": !p.api_key.is_empty(),
        })).collect::<Vec<_>>(),
        "active_provider": s.active_provider,
        "base_url": active.base_url,
        "model": active.model,
        "api_key_set": !active.api_key.is_empty(),
        "workspace": s.workspace,
        "approval_mode": s.approval_mode,
        "max_steps": s.max_steps,
        "command_timeout": s.command_timeout,
        "system_prompt": s.system_prompt,
        "compact_threshold_tokens": s.compact_threshold_tokens,
    })
}

#[tauri::command]
fn bootstrap(state: State<'_, AppState>) -> Value {
    let settings = state.settings.lock().unwrap();
    let mut store = state.store.lock().unwrap();
    // app mati/restart di tengah tugas: "running" tertinggal -> tawarkan Resume
    let mut changed = false;
    for c in store.chats.iter_mut() {
        if c.run_state == "running" { c.run_state = "interrupted".into(); changed = true; }
    }
    if changed { store.save(); }
    json!({
        "settings": settings_public(&settings),
        "chats": store.chats.iter().map(|c| json!({
            "id": c.id, "title": c.title, "updated_at": c.updated_at,
            "messages": c.messages,
            "run_state": c.run_state, "last_task": c.last_task,
            "context_tokens": estimate_tokens_messages(&c.api_messages),
        })).collect::<Vec<_>>(),
        "skills": skills_public(&state.skills.lock().unwrap()),
        "running": state.running.lock().unwrap().is_some(),
    })
}

#[tauri::command]
fn save_settings(state: State<'_, AppState>, input: Value) -> Result<Value, String> {
    let mut s = state.settings.lock().unwrap();
    if let Some(v) = input["base_url"].as_str() { s.base_url = v.trim().to_string(); }
    if let Some(v) = input["model"].as_str() { s.model = v.trim().to_string(); }
    // api_key kosong = jangan ubah yang tersimpan
    if let Some(v) = input["api_key"].as_str() {
        if !v.trim().is_empty() { s.api_key = v.trim().to_string(); }
    }
    if let Some(v) = input["workspace"].as_str() { s.workspace = v.trim().to_string(); }
    if let Some(v) = input["approval_mode"].as_str() { s.approval_mode = v.to_string(); }
    // langkah agent TANPA BATAS; max_steps lama diabaikan sepenuhnya
    s.max_steps = 0;
    if let Some(v) = input["command_timeout"].as_u64() { s.command_timeout = v.clamp(5, 3600); }
    if let Some(v) = input["system_prompt"].as_str() { s.system_prompt = v.to_string(); }
    if let Some(v) = input["compact_threshold_tokens"].as_u64() {
        s.compact_threshold_tokens = v.clamp(50_000, 2_000_000);
    }
    if let Some(list) = input["providers"].as_array() {
        let old = s.providers.clone();
        let mut providers = vec![];
        for (i, p) in list.iter().enumerate() {
            let key_in = p["api_key"].as_str().unwrap_or("").trim().to_string();
            // key kosong = pertahankan key tersimpan profil yang sama (nama/base_url cocok)
            let kept = old.iter().find(|o| o.name == p["name"].as_str().unwrap_or("")
                || (i < old.len() && o.base_url == p["base_url"].as_str().unwrap_or("")))
                .map(|o| o.api_key.clone()).unwrap_or_default();
            providers.push(Provider {
                name: p["name"].as_str().unwrap_or("Provider").trim().to_string(),
                base_url: p["base_url"].as_str().unwrap_or("").trim().to_string(),
                model: p["model"].as_str().unwrap_or("").trim().to_string(),
                api_key: if key_in.is_empty() { kept } else { key_in },
            });
        }
        s.providers = providers;
    }
    if let Some(v) = input["active_provider"].as_u64() {
        s.active_provider = (v as usize).min(s.providers.len().saturating_sub(1));
    }
    s.migrate_providers();
    // field tunggal dari UI lama menimpa provider aktif
    if input.get("providers").is_none() {
        let idx = s.active_provider;
        let (bu, mo, ak) = (s.base_url.clone(), s.model.clone(), s.api_key.clone());
        if let Some(p) = s.providers.get_mut(idx) {
            p.base_url = bu;
            p.model = mo;
            if !ak.is_empty() { p.api_key = ak; }
        }
        s.sync_legacy();
    }
    s.save().map_err(|e| e.to_string())?;
    Ok(settings_public(&s))
}

#[tauri::command]
fn test_provider(state: State<'_, AppState>, base_url: String, api_key: String,
                 provider_index: Option<usize>) -> Result<Value, String> {
    // api_key kosong -> pakai key tersimpan profil itu
    let key = if api_key.trim().is_empty() {
        let s = state.settings.lock().unwrap();
        provider_index.and_then(|i| s.providers.get(i)).map(|p| p.api_key.clone())
            .unwrap_or_else(|| s.active().api_key)
    } else { api_key.trim().to_string() };
    let models = list_models(base_url.trim(), &key)?;
    Ok(json!({"ok": true, "count": models.len(), "models": models}))
}


fn skills_public(store: &SkillStore) -> Value {
    json!(store.skills.iter().map(|s| json!({
        "id": s.id, "name": s.name, "description": s.description,
        "content": s.content, "enabled": s.enabled, "builtin": s.builtin,
    })).collect::<Vec<_>>())
}

#[tauri::command]
fn list_skills(state: State<'_, AppState>) -> Value {
    skills_public(&state.skills.lock().unwrap())
}

#[tauri::command]
fn save_skill(state: State<'_, AppState>, input: Value) -> Result<Value, String> {
    let name = input["name"].as_str().unwrap_or("").trim().to_string();
    let content = input["content"].as_str().unwrap_or("").trim().to_string();
    if name.is_empty() { return Err("Nama skill wajib diisi bolo".into()); }
    if content.is_empty() { return Err("Isi skill wajib diisi bolo".into()); }
    let skill = Skill {
        id: input["id"].as_str().unwrap_or("").to_string(),
        name,
        description: input["description"].as_str().unwrap_or("").trim().to_string(),
        content,
        enabled: input["enabled"].as_bool().unwrap_or(true),
        builtin: false,
    };
    let mut store = state.skills.lock().unwrap();
    store.upsert(skill);
    Ok(skills_public(&store))
}

#[tauri::command]
fn import_skill(state: State<'_, AppState>, file_name: String, content: String) -> Result<Value, String> {
    if content.trim().is_empty() { return Err("File skill kosong bolo".into()); }
    if content.len() > 200_000 { return Err("File skill terlalu besar (maks 200 KB) bolo".into()); }
    let fallback = file_name.trim_end_matches(".md").trim_end_matches(".MD")
        .trim_end_matches("SKILL").trim_matches(|c| c == '-' || c == '_' || c == ' ')
        .to_string();
    let skill = parse_skill_md(&content, if fallback.is_empty() { "Skill import" } else { &fallback });
    let mut store = state.skills.lock().unwrap();
    let saved = store.upsert(skill);
    Ok(json!({"skills": skills_public(&store), "imported": saved.name}))
}

#[tauri::command]
fn toggle_skill(state: State<'_, AppState>, skill_id: String, enabled: bool) -> Value {
    let mut store = state.skills.lock().unwrap();
    store.set_enabled(&skill_id, enabled);
    skills_public(&store)
}

#[tauri::command]
fn delete_skill(state: State<'_, AppState>, skill_id: String) -> Value {
    let mut store = state.skills.lock().unwrap();
    store.delete(&skill_id);
    skills_public(&store)
}

// ------------------------------------------------------------ file explorer
fn workspace_path(state: &State<'_, AppState>) -> Result<std::path::PathBuf, String> {
    let s = state.settings.lock().unwrap();
    if s.workspace.is_empty() || !std::path::Path::new(&s.workspace).is_dir() {
        return Err("Workspace belum dipilih / tidak ada. Pilih folder dulu bolo.".into());
    }
    Ok(std::path::PathBuf::from(&s.workspace))
}

#[tauri::command]
fn explorer_list_cmd(state: State<'_, AppState>, path: Option<String>) -> Result<Value, String> {
    let ws = workspace_path(&state)?;
    explorer_list(&ws, path.as_deref().unwrap_or(""))
}

#[tauri::command]
fn explorer_search_cmd(state: State<'_, AppState>, query: String) -> Result<Value, String> {
    let ws = workspace_path(&state)?;
    explorer_search(&ws, &query)
}

#[tauri::command]
fn explorer_read_cmd(state: State<'_, AppState>, path: String) -> Result<Value, String> {
    let ws = workspace_path(&state)?;
    explorer_read(&ws, &path)
}

/// Buka lokasi file/folder di Windows Explorer (file terpilih/highlight).
#[tauri::command]
fn explorer_reveal(state: State<'_, AppState>, path: String) -> Result<(), String> {
    let ws = workspace_path(&state)?;
    let target = resolve_in_workspace(&ws, if path.is_empty() { "." } else { &path })?;
    #[cfg(windows)]
    {
        let arg = format!("/select,{}", target.display());
        let mut c = std::process::Command::new("explorer");
        c.arg(&arg);
        hide_child_window(&mut c);
        c.spawn().map_err(|e| e.to_string())?;
    }
    #[cfg(not(windows))]
    {
        let _ = &target;
    }
    Ok(())
}

#[tauri::command]
fn explorer_rename_cmd(state: State<'_, AppState>, path: String, new_name: String)
    -> Result<Value, String> {
    let ws = workspace_path(&state)?;
    explorer_rename(&ws, &path, &new_name)
}

#[tauri::command]
fn explorer_delete_cmd(state: State<'_, AppState>, path: String) -> Result<Value, String> {
    let ws = workspace_path(&state)?;
    explorer_delete(&ws, &path)
}

#[tauri::command]
fn explorer_create_cmd(state: State<'_, AppState>, parent: String, name: String, is_dir: bool)
    -> Result<Value, String> {
    let ws = workspace_path(&state)?;
    explorer_create(&ws, &parent, &name, is_dir)
}

#[tauri::command]
fn new_chat(state: State<'_, AppState>) -> Value {
    let mut store = state.store.lock().unwrap();
    let chat = store.new_chat();
    json!({"id": chat.id, "title": chat.title, "messages": chat.messages})
}

#[tauri::command]
fn delete_chat(state: State<'_, AppState>, chat_id: String) {
    state.store.lock().unwrap().delete(&chat_id);
}

#[tauri::command]
fn approve(state: State<'_, AppState>, approval_id: String, approved: bool) {
    if let Some(tx) = state.approvals.lock().unwrap().remove(&approval_id) {
        let _ = tx.send(approved);
    }
}

#[tauri::command]
fn stop_agent(state: State<'_, AppState>) {
    // set flag stop DAN lepas slot paksa: run yang nyangkut tidak boleh
    // memblokir pesan berikutnya selamanya (finish_run thread lama aman,
    // generasinya sudah tidak cocok).
    if let Some((_, stop)) = state.running.lock().unwrap().take() {
        stop.store(true, Ordering::SeqCst);
    }
    *state.executor.lock().unwrap() = None;
    if let Some(exec) = state.executor.lock().unwrap().as_ref() {
        exec.stop_now();
    }
    stop_logcat_session(&state);
    // lepas semua approval yang menggantung sebagai "tolak"
    let pending: Vec<_> = state.approvals.lock().unwrap().drain().collect();
    for (_, tx) in pending { let _ = tx.send(false); }
}

/// Klaim slot run baru; None bila masih ada run aktif.
fn claim_run(state: &AppState) -> Option<(u64, Arc<AtomicBool>)> {
    let mut running = state.running.lock().unwrap();
    if running.is_some() { return None; }
    let mut gen = state.run_gen.lock().unwrap();
    *gen += 1;
    let stop = Arc::new(AtomicBool::new(false));
    *running = Some((*gen, stop.clone()));
    Some((*gen, stop))
}

/// Seperti claim_run, tapi bila run lama sedang dihentikan (Stop ditekan),
/// tunggu slotnya bebas maks ~3 detik supaya pesan berikutnya bisa langsung
/// dikirim tanpa error "masih bekerja".
fn claim_run_wait(state: &AppState) -> Option<(u64, Arc<AtomicBool>)> {
    for _ in 0..60 {
        if let Some(r) = claim_run(state) { return Some(r); }
        let stopping = matches!(&*state.running.lock().unwrap(),
                                Some((_, stop)) if stop.load(Ordering::SeqCst));
        if !stopping { return None; }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    claim_run(state)
}

/// Lepas slot hanya bila masih milik run ini (thread lama yang baru
/// selesai sesudah Stop tidak boleh menghapus run baru / menimpa history).
fn finish_run(state: &AppState, gen: u64) -> bool {
    let mut running = state.running.lock().unwrap();
    if matches!(&*running, Some((g, _)) if *g == gen) {
        *running = None;
        *state.executor.lock().unwrap() = None;
        true
    } else { false }
}

#[tauri::command]
fn pick_folder(app: tauri::AppHandle<tauri::Wry>) -> Option<String> {
    // Dialog folder native Windows lewat PowerShell (tanpa plugin tambahan = enteng)
    #[cfg(windows)]
    {
        let _ = &app;
        let script = "Add-Type -AssemblyName System.Windows.Forms; \
                      $d = New-Object System.Windows.Forms.FolderBrowserDialog; \
                      $d.Description = 'Pilih workspace Darmady Agent'; \
                      if ($d.ShowDialog() -eq 'OK') { Write-Output $d.SelectedPath }";
        // CREATE_NO_WINDOW: konsol PowerShell sembunyi, dialog folder tetap muncul
        let mut c = std::process::Command::new("powershell");
        c.args(["-NoProfile", "-WindowStyle", "Hidden", "-STA", "-Command", script]);
        hide_child_window(&mut c);
        let out = c.output().ok()?;
        let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if path.is_empty() { None } else { Some(path) }
    }
    #[cfg(not(windows))]
    {
        let _ = &app;
        None
    }
}

#[tauri::command]
fn send_message(app: tauri::AppHandle<tauri::Wry>, state: State<'_, AppState>,
                chat_id: String, text: String) -> Result<(), String> {
    let settings = state.settings.lock().unwrap().clone();
    let skills_prompt = state.skills.lock().unwrap().enabled_prompt();
    if settings.active().api_key.is_empty() {
        return Err("Belum ada provider. Buka Settings, klik + Tambah, isi provider manual dulu bolo.".into());
    }
    if settings.workspace.is_empty() || !std::path::Path::new(&settings.workspace).is_dir() {
        return Err("Workspace belum dipilih / tidak ada. Buka Settings dan pilih folder workspace.".into());
    }

    // simpan pesan user + siapkan api_messages
    let mut api_messages = {
        let mut store = state.store.lock().unwrap();
        let chat = store.get_mut(&chat_id).ok_or("Chat tidak ditemukan")?;
        if chat.messages.is_empty() {
            chat.title = text.chars().take(48).collect();
        }
        chat.messages.push(json!({"role":"user","text":text}));
        chat.api_messages.push(json!({"role":"user","content":text}));
        chat.run_state = "running".into();
        chat.last_task = text.chars().take(300).collect();
        let msgs = chat.api_messages.clone();
        store.touch(&chat_id);
        msgs
    };

    let (gen, stop) = claim_run_wait(&state)
        .ok_or("Agent masih bekerja, tunggu atau tekan Stop.")?;
    spawn_agent_run(app, chat_id, settings, skills_prompt, api_messages, gen, stop);
    Ok(())
}

/// Lanjutkan tugas yang terhenti (Stop/error/app restart) dari history +
/// checkpoint terakhir, tanpa user mengetik ulang tugasnya.
#[tauri::command]
fn resume_chat(app: tauri::AppHandle<tauri::Wry>, state: State<'_, AppState>,
               chat_id: String) -> Result<(), String> {
    let settings = state.settings.lock().unwrap().clone();
    let skills_prompt = state.skills.lock().unwrap().enabled_prompt();
    if settings.active().api_key.is_empty() {
        return Err("Belum ada provider. Buka Settings, klik + Tambah, isi provider manual dulu bolo.".into());
    }
    if settings.workspace.is_empty() || !std::path::Path::new(&settings.workspace).is_dir() {
        return Err("Workspace belum dipilih / tidak ada. Buka Settings dan pilih folder workspace.".into());
    }
    let cont = "Lanjutkan tugas sebelumnya dari titik terakhir. Periksa hasil tool/langkah                 yang sudah tercatat di riwayat, jangan ulangi yang sudah beres,                 lalu kerjakan sisanya sampai selesai.";
    let api_messages = {
        let mut store = state.store.lock().unwrap();
        let chat = store.get_mut(&chat_id).ok_or("Chat tidak ditemukan")?;
        chat.messages.push(json!({"role":"user","text":"▶ Lanjutkan tugas sebelumnya"}));
        chat.api_messages.push(json!({"role":"user","content":cont}));
        chat.run_state = "running".into();
        let msgs = chat.api_messages.clone();
        store.touch(&chat_id);
        msgs
    };
    let (gen, stop) = claim_run_wait(&state)
        .ok_or("Agent masih bekerja, tunggu atau tekan Stop.")?;
    spawn_agent_run(app, chat_id, settings, skills_prompt, api_messages, gen, stop);
    Ok(())
}

/// Abaikan tawaran Resume (bar disembunyikan permanen untuk tugas itu).
#[tauri::command]
fn dismiss_resume(state: State<'_, AppState>, chat_id: String) {
    let mut store = state.store.lock().unwrap();
    if let Some(chat) = store.get_mut(&chat_id) {
        if chat.run_state == "interrupted" || chat.run_state == "error" {
            chat.run_state = "idle".into();
        }
    }
    store.save();
}

fn spawn_agent_run(app: tauri::AppHandle<tauri::Wry>, chat_id: String,
                   settings: Settings, skills_prompt: String,
                   mut api_messages: Vec<Value>, gen: u64, stop: Arc<AtomicBool>) {
    let app2 = app.clone();
    std::thread::spawn(move || {
        let state = app2.state::<AppState>();

        // approval: kirim event ke UI, tunggu jawaban modal
        let approvals_app = app2.clone();
        let approve: darmady_core::ApproveFn = Arc::new(move |name: &str, args: &Value| {
            let id = format!("appr-{}", std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
            let (tx, rx) = std::sync::mpsc::channel::<bool>();
            approvals_app.state::<AppState>().approvals.lock().unwrap().insert(id.clone(), tx);
            let _ = approvals_app.emit("agent-event", json!({
                "type": "approval", "approval_id": id, "name": name, "args": args,
            }));
            rx.recv_timeout(std::time::Duration::from_secs(600)).unwrap_or(false)
        });

        let mut executor = ToolExecutor::new(
            &settings.workspace, &settings.approval_mode, Some(approve),
            stop.clone(), settings.command_timeout,
        );
        executor.search_url = settings.search_url.clone();
        executor.search_token = settings.search_token.clone();
        let executor = Arc::new(executor);
        *state.executor.lock().unwrap() = Some(executor.clone());

        let emit_app = app2.clone();
        let chat_id2 = chat_id.clone();
        let on_event = move |event: Value| {
            // catat ke history untuk pesan yang perlu tampil lagi
            match event["type"].as_str().unwrap_or("") {
                "assistant" => {
                    let st = emit_app.state::<AppState>();
                    let mut store = st.store.lock().unwrap();
                    if let Some(chat) = store.get_mut(&chat_id2) {
                        chat.messages.push(json!({"role":"assistant","text":event["text"]}));
                    }
                    store.save();
                }
                "tool_result" => {
                    let st = emit_app.state::<AppState>();
                    let mut store = st.store.lock().unwrap();
                    if let Some(chat) = store.get_mut(&chat_id2) {
                        chat.messages.push(json!({
                            "role":"tool","text":event["result"],
                            "meta":{"name":event["name"],"args":event["args"]},
                        }));
                    }
                    store.save();
                }
                "compact" => {
                    let st = emit_app.state::<AppState>();
                    let mut store = st.store.lock().unwrap();
                    if let Some(chat) = store.get_mut(&chat_id2) {
                        chat.messages.push(json!({"role":"compact","text":event["text"]}));
                    }
                    store.save();
                }
                "checkpoint" => {
                    // persist api_messages tiap langkah: Resume sesudah
                    // Stop/error/restart lanjut dari sini, bukan dari nol
                    let st = emit_app.state::<AppState>();
                    let mut store = st.store.lock().unwrap();
                    if let Some(chat) = store.get_mut(&chat_id2) {
                        if let Some(msgs) = event["messages"].as_array() {
                            chat.api_messages = msgs.clone();
                        }
                        chat.run_state = "running".into();
                    }
                    store.save();
                    return; // jangan kirim payload raksasa ke UI
                }
                _ => {}
            }
            let _ = emit_app.emit("agent-event", event);
        };

        let result = run_agent(&settings, &mut api_messages, &executor, &on_event, &stop, &skills_prompt);
        let final_state = if result.is_err() { "error" }
            else if stop.load(Ordering::SeqCst) { "interrupted" }
            else { "done" };
        if let Err(e) = &result {
            let st = app2.state::<AppState>();
            {
                let mut store = st.store.lock().unwrap();
                if let Some(chat) = store.get_mut(&chat_id) {
                    chat.messages.push(json!({"role":"error","text":e}));
                }
                store.save();
            }
            let _ = app2.emit("agent-event", json!({"type":"error","text":e}));
        }

        // simpan api_messages final hanya bila run ini masih pemilik slot;
        // sesudah Stop + kirim pesan baru, thread lama tidak menimpa history
        let still_owner = matches!(&*state.running.lock().unwrap(),
                                   Some((g, _)) if *g == gen);
        if still_owner {
            let st = app2.state::<AppState>();
            let mut store = st.store.lock().unwrap();
            if let Some(chat) = store.get_mut(&chat_id) {
                chat.api_messages = api_messages;
                chat.run_state = final_state.into();
            }
            store.touch(&chat_id);
        }
        if finish_run(&state, gen) {
            let _ = app2.emit("agent-event", json!({"type":"done","run_state":final_state}));
        }
    });
}

/// /compact manual: ringkas konteks chat ini sekarang juga.
#[tauri::command]
fn compact_chat(app: tauri::AppHandle<tauri::Wry>, state: State<'_, AppState>,
                chat_id: String) -> Result<(), String> {
    let settings = state.settings.lock().unwrap().clone();
    if settings.active().api_key.is_empty() {
        return Err("Belum ada provider. Buka Settings, klik + Tambah, isi provider manual dulu bolo.".into());
    }
    let mut api_messages = {
        let store = state.store.lock().unwrap();
        let chat = store.get(&chat_id).ok_or("Chat tidak ditemukan")?;
        chat.api_messages.clone()
    };
    let (gen, stop) = claim_run_wait(&state)
        .ok_or("Agent masih bekerja, tunggu atau tekan Stop.")?;
    std::thread::spawn(move || {
        let _ = app.emit("agent-event", json!({"type":"status","text":"🧹 Compact konteks..."}));
        match compact_api_messages_cancellable(&settings, &mut api_messages, true, &stop) {
            Ok(Some(info)) => {
                let st = app.state::<AppState>();
                {
                    let mut store = st.store.lock().unwrap();
                    if let Some(chat) = store.get_mut(&chat_id) {
                        chat.api_messages = api_messages;
                        chat.messages.push(json!({"role":"compact","text":info["text"]}));
                    }
                    store.touch(&chat_id);
                }
                let _ = app.emit("agent-event", info);
            }
            Ok(None) => {
                let text = "🧹 Konteks masih pendek, belum perlu di-compact bolo.";
                let st = app.state::<AppState>();
                {
                    let mut store = st.store.lock().unwrap();
                    if let Some(chat) = store.get_mut(&chat_id) {
                        chat.messages.push(json!({"role":"compact","text":text}));
                    }
                    store.save();
                }
                let _ = app.emit("agent-event", json!({
                    "type":"compact","text":text,
                    "after_tokens": estimate_tokens_messages(&api_messages),
                }));
            }
            Err(e) if e == darmady_core::CANCELLED => {
                let _ = app.emit("agent-event", json!({"type":"status","text":"Dihentikan."}));
            }
            Err(e) => {
                let _ = app.emit("agent-event", json!({
                    "type":"error","text":format!("Compact gagal: {}", e)}));
            }
        }
        if finish_run(&app.state::<AppState>(), gen) {
            let _ = app.emit("agent-event", json!({"type":"done"}));
        }
    });
    Ok(())
}


// ------------------------------------------------------------ ADB logcat panel
fn stop_logcat_session(state: &AppState) {
    if let Some(session) = state.logcat.lock().unwrap().take() {
        session.stop.store(true, Ordering::SeqCst);
        kill_process_tree(session.pid);
    }
}

#[tauri::command]
fn adb_devices_cmd() -> Result<Value, String> {
    let adb = find_adb().ok_or(ADB_NOT_FOUND)?;
    let out = adb_capture(&adb, &["devices".into(), "-l".into()], 20)?;
    Ok(json!({"adb_path": adb.display().to_string(), "devices": parse_adb_devices(&out)}))
}

/// Mulai stream logcat live; baris dikirim ke UI sebagai event
/// "logcat-event" {type:"lines", lines:[...]} dibatch ~120ms supaya
/// UI tidak kebanjiran. Filter package di-resolve ke PID saat start.
#[tauri::command]
fn adb_logcat_start(app: tauri::AppHandle<tauri::Wry>, state: State<'_, AppState>,
                    serial: String, package: String, tag: String, level: String)
    -> Result<Value, String> {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    let adb = find_adb().ok_or(ADB_NOT_FOUND)?;
    let serial = serial.trim().to_string();
    let package = package.trim().to_string();
    let mut note = String::new();
    let mut pid: Option<String> = None;
    if !package.is_empty() {
        validate_adb_token(&package, "package")?;
        match adb_package_pid(&adb, &serial, &package) {
            Some(p) => { note = format!("package {} PID {}", package, p); pid = Some(p); }
            None => note = format!("package {} tidak sedang jalan, logcat tanpa filter PID (start ulang sesudah app dibuka)", package),
        }
    }
    let argv = build_logcat_args(&serial, None, false, tag.trim(), level.trim(), pid.as_deref())?;
    stop_logcat_session(&state);
    let mut cmd = Command::new(&adb);
    cmd.args(&argv);
    hide_child_window(&mut cmd);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().map_err(|e| format!("Gagal menjalankan adb logcat: {}", e))?;
    let child_pid = child.id();
    let stop = Arc::new(AtomicBool::new(false));
    *state.logcat.lock().unwrap() = Some(LogcatSession { pid: child_pid, stop: stop.clone() });

    let (tx, rx) = std::sync::mpsc::channel::<String>();
    if let Some(out) = child.stdout.take() {
        let tx2 = tx.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines() {
                match line {
                    Ok(l) => { if tx2.send(l).is_err() { break; } }
                    Err(_) => break,
                }
            }
        });
    }
    if let Some(err) = child.stderr.take() {
        let tx2 = tx.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(err).lines() {
                match line {
                    Ok(l) => { if tx2.send(format!("[adb] {}", l)).is_err() { break; } }
                    Err(_) => break,
                }
            }
        });
    }
    drop(tx);
    // emitter: batch baris, hormati stop, kabari UI saat stream berakhir
    std::thread::spawn(move || {
        let mut batch: Vec<String> = vec![];
        loop {
            match rx.recv_timeout(std::time::Duration::from_millis(120)) {
                Ok(line) => {
                    batch.push(line);
                    while batch.len() < 500 {
                        match rx.try_recv() {
                            Ok(l) => batch.push(l),
                            Err(_) => break,
                        }
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    if !batch.is_empty() {
                        let _ = app.emit("logcat-event", json!({"type":"lines","lines":batch}));
                    }
                    let _ = child.wait();
                    let st = app.state::<AppState>();
                    let mut slot = st.logcat.lock().unwrap();
                    if matches!(&*slot, Some(s) if s.pid == child_pid) { *slot = None; }
                    drop(slot);
                    let _ = app.emit("logcat-event", json!({"type":"ended"}));
                    return;
                }
            }
            if !batch.is_empty() {
                let _ = app.emit("logcat-event", json!({"type":"lines","lines":std::mem::take(&mut batch)}));
            }
            if stop.load(Ordering::SeqCst) {
                // proses sudah dibunuh stop_logcat_session; drain sebentar lalu selesai
                std::thread::sleep(std::time::Duration::from_millis(150));
                let _ = child.wait();
                let _ = app.emit("logcat-event", json!({"type":"ended"}));
                return;
            }
        }
    });
    Ok(json!({"ok": true, "note": note, "adb_path": adb.display().to_string()}))
}

#[tauri::command]
fn adb_logcat_stop(state: State<'_, AppState>) {
    stop_logcat_session(&state);
}

#[tauri::command]
fn adb_logcat_clear(serial: String) -> Result<(), String> {
    let adb = find_adb().ok_or(ADB_NOT_FOUND)?;
    validate_adb_token(serial.trim(), "serial")?;
    let mut args: Vec<String> = vec![];
    if !serial.trim().is_empty() {
        args.push("-s".into());
        args.push(serial.trim().into());
    }
    args.push("logcat".into());
    args.push("-c".into());
    adb_capture(&adb, &args, 20)?;
    Ok(())
}

/// Simpan log panel ke workspace: logcat-YYYYMMDD-HHMMSS.log
#[tauri::command]
fn adb_logcat_save(state: State<'_, AppState>, content: String) -> Result<Value, String> {
    let ws = workspace_path(&state)?;
    if content.len() > 20_000_000 { return Err("Log terlalu besar untuk disimpan.".into()); }
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    // WIB = UTC+7
    let name = format!("logcat-{}.log", format_wib_stamp(secs + 7 * 3600));
    let path = ws.join(&name);
    std::fs::write(&path, &content).map_err(|e| e.to_string())?;
    Ok(json!({"path": name, "bytes": content.len()}))
}

/// Epoch detik -> "YYYYMMDD-HHMMSS" (konversi kalender sipil, tanpa chrono).
fn format_wib_stamp(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let tod = secs % 86_400;
    let (hh, mm, ss) = (tod / 3600, (tod % 3600) / 60, tod % 60);
    // algoritma civil-from-days (Howard Hinnant)
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{:04}{:02}{:02}-{:02}{:02}{:02}", y, m, d, hh, mm, ss)
}

/// Log startup ke %APPDATA%\DarmadyAgent\startup.log supaya kegagalan
/// membuka app tidak diam saja (GUI subsystem tidak punya konsol).
fn startup_log(msg: &str) {
    let dir = app_data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let line = format!("[{} WIB] {}\n", format_wib_stamp(secs + 7 * 3600), msg);
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true)
        .open(dir.join("startup.log")) {
        let _ = f.write_all(line.as_bytes());
    }
}

#[cfg(windows)]
fn show_error_box(text: &str) {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    extern "system" {
        fn MessageBoxW(hwnd: *mut std::ffi::c_void, text: *const u16,
                       caption: *const u16, flags: u32) -> i32;
    }
    let wide = |s: &str| OsStr::new(s).encode_wide().chain([0]).collect::<Vec<u16>>();
    let (t, c) = (wide(text), wide("Darmady Agent"));
    unsafe { MessageBoxW(std::ptr::null_mut(), t.as_ptr(), c.as_ptr(), 0x10); }
}
#[cfg(not(windows))]
fn show_error_box(_text: &str) {}

pub fn run() {
    startup_log(&format!("start v{} pid={}", env!("CARGO_PKG_VERSION"), std::process::id()));
    std::panic::set_hook(Box::new(|info| {
        startup_log(&format!("PANIC: {}", info));
        show_error_box(&format!(
            "Darmady Agent gagal dibuka:\n{}\n\nDetail: %APPDATA%\\DarmadyAgent\\startup.log", info));
    }));
    let result = tauri::Builder::default()
        .manage(AppState {
            settings: Mutex::new(Settings::load()),
            store: Mutex::new(ChatStore::load()),
            running: Mutex::new(None),
            run_gen: Mutex::new(0),
            executor: Mutex::new(None),
            approvals: Mutex::new(HashMap::new()),
            skills: Mutex::new(SkillStore::load()),
            logcat: Mutex::new(None),
        })
        .invoke_handler(tauri::generate_handler![
            bootstrap, save_settings, test_provider, new_chat, delete_chat,
            approve, stop_agent, pick_folder, send_message, resume_chat, dismiss_resume, compact_chat,
            list_skills, save_skill, import_skill, toggle_skill, delete_skill,
            explorer_list_cmd, explorer_search_cmd, explorer_read_cmd, explorer_reveal,
            explorer_rename_cmd, explorer_delete_cmd, explorer_create_cmd,
            adb_devices_cmd, adb_logcat_start, adb_logcat_stop, adb_logcat_clear, adb_logcat_save,
        ])
        .run(tauri::generate_context!());
    match result {
        Ok(()) => startup_log("exit normal"),
        Err(e) => {
            startup_log(&format!("ERROR run: {}", e));
            show_error_box(&format!(
                "Darmady Agent gagal dibuka:\n{}\n\nDetail: %APPDATA%\\DarmadyAgent\\startup.log", e));
        }
    }
}
