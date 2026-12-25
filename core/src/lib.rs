//! Darmady IDE core: settings, history, tools, OpenAI-compatible agent loop.
//! Pure Rust, no UI. Shared by the Tauri shell; unit-testable on any OS.
//! No secrets embedded; API key entered by user, DPAPI-encrypted on Windows
//! (%APPDATA%\DarmadyIDE\settings.json).

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Sembunyikan jendela konsol proses anak di Windows (CREATE_NO_WINDOW).
/// Output tetap tertangkap lewat pipe dan ditampilkan di UI; tanpa ini
/// jendela biru PowerShell/cmd muncul di foreground tiap perintah jalan.
pub fn hide_child_window(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Sentinel error saat pengguna menekan Stop di tengah request HTTP.
pub const CANCELLED: &str = "__DIBATALKAN_PENGGUNA__";

/// Jalankan pekerjaan blocking (HTTP) di thread terpisah sambil memantau
/// flag stop tiap 50ms. Begitu Stop ditekan, pemanggil langsung kembali
/// dengan Err(CANCELLED) — tidak menunggu timeout HTTP (dulu sampai 300
/// detik, UI nyangkut di "Berpikir..."). Thread HTTP-nya ditinggal dan
/// mati sendiri saat respons/timeout tiba; hasilnya dibuang.
pub fn run_cancellable<T, F>(stop: &Arc<AtomicBool>, work: F) -> Result<T, String>
where T: Send + 'static, F: FnOnce() -> Result<T, String> + Send + 'static {
    if stop.load(Ordering::SeqCst) { return Err(CANCELLED.into()); }
    let (tx, rx) = std::sync::mpsc::channel::<Result<T, String>>();
    std::thread::spawn(move || { let _ = tx.send(work()); });
    loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(r) => return r,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if stop.load(Ordering::SeqCst) { return Err(CANCELLED.into()); }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err("Thread request mati tak terduga.".into());
            }
        }
    }
}

pub const DEFAULT_BASE_URL: &str = "";
pub const DEFAULT_MODEL: &str = "";
include!(concat!(env!("OUT_DIR"), "/embedded_search.rs"));
fn decode_embedded(data: &[u8]) -> String {
    String::from_utf8_lossy(&data.iter().enumerate()
        .map(|(i,b)| b ^ 0x5Au8 ^ (i as u8).wrapping_mul(31)).collect::<Vec<_>>()).into_owned()
}
/// Web search embedded: endpoint+token bawaan build, tidak tampil di UI/Settings.
pub fn embedded_search_url() -> String { decode_embedded(EMBEDDED_SEARCH_URL) }
pub fn embedded_search_token() -> String { decode_embedded(EMBEDDED_SEARCH_TOKEN) }
pub const DEFAULT_SEARCH_URL: &str = "";
const MAX_OUTPUT: usize = 60_000; // batas hasil tool yang ditampilkan UI
/// Batas hasil tool yang dikirim ke MODEL (~2K token). Output penuh tetap
/// tampil di UI; ke model cukup kepala+ekor supaya request tidak membengkak
/// (penyebab utama lambat: input ~80K token dari dump smali berulang).
pub const MODEL_TOOL_RESULT_MAX_CHARS: usize = 8_000;
/// Anggaran total payload riwayat per request (~30K token). Di atas ini,
/// hasil tool lama dipangkas agresif sebelum dikirim.
pub const REQUEST_HISTORY_MAX_CHARS: usize = 160_000;
const SKIP_DIRS: &[&str] = &[".git", "__pycache__", "node_modules", ".venv", "venv", ".idea", ".vscode", "target"];

pub fn app_data_dir() -> PathBuf {
    if cfg!(windows) {
        if let Ok(appdata) = std::env::var("APPDATA") {
            return PathBuf::from(appdata).join("DarmadyIDE");
        }
        if let Ok(home) = std::env::var("USERPROFILE") {
            return PathBuf::from(home).join("AppData").join("Roaming").join("DarmadyIDE");
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".config").join("darmady-ide")
}

fn now_secs() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn new_id() -> String {
    // 12 hex chars from time + pid + counter (no uuid dep needed)
    use std::sync::atomic::AtomicU64;
    static CTR: AtomicU64 = AtomicU64::new(0);
    let n = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0)
        ^ ((std::process::id() as u64) << 32)
        ^ CTR.fetch_add(0x9e3779b97f4a7c15, Ordering::Relaxed);
    format!("{:012x}", n & 0xffff_ffff_ffff)
}

// ------------------------------------------------------------------ DPAPI
#[cfg(windows)]
fn dpapi(data: &[u8], encrypt: bool) -> Option<Vec<u8>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPT_INTEGER_BLOB,
    };
    unsafe {
        let mut input = CRYPT_INTEGER_BLOB {
            cbData: data.len() as u32,
            pbData: data.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
        let ok = if encrypt {
            CryptProtectData(&mut input, std::ptr::null(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), 0, &mut output)
        } else {
            CryptUnprotectData(&mut input, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), 0, &mut output)
        };
        if ok == 0 || output.pbData.is_null() {
            return None;
        }
        let out = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        LocalFree(output.pbData as _);
        Some(out)
    }
}
#[cfg(not(windows))]
fn dpapi(_data: &[u8], _encrypt: bool) -> Option<Vec<u8>> { None }

pub fn protect_secret(text: &str) -> String {
    use base64::Engine;
    if text.is_empty() { return String::new(); }
    match dpapi(text.as_bytes(), true) {
        Some(enc) => format!("dpapi:{}", base64::engine::general_purpose::STANDARD.encode(enc)),
        None => format!("plain:{}", base64::engine::general_purpose::STANDARD.encode(text.as_bytes())),
    }
}

pub fn unprotect_secret(stored: &str) -> String {
    use base64::Engine;
    if stored.is_empty() { return String::new(); }
    let eng = base64::engine::general_purpose::STANDARD;
    if let Some(b64) = stored.strip_prefix("dpapi:") {
        if let Ok(raw) = eng.decode(b64) {
            if let Some(dec) = dpapi(&raw, false) {
                return String::from_utf8_lossy(&dec).into_owned();
            }
        }
        return String::new();
    }
    if let Some(b64) = stored.strip_prefix("plain:") {
        if let Ok(raw) = eng.decode(b64) {
            return String::from_utf8_lossy(&raw).into_owned();
        }
        return String::new();
    }
    stored.to_string()
}

// ------------------------------------------------------------------ Settings
fn default_search_url() -> String { embedded_search_url() }
fn default_search_token() -> String { embedded_search_token() }
fn default_prompt() -> String {
    "Kamu adalah Darmady IDE, asisten AI agent di PC pengguna. \
     Jawab dalam bahasa pengguna (default Bahasa Indonesia, singkat dan jelas). \
     Gunakan tools untuk membaca/menulis file dan menjalankan perintah di workspace \
     bila tugas membutuhkannya. Periksa dulu sebelum mengubah, verifikasi hasil \
     setelah mengubah, dan laporkan bukti hasil (output perintah / isi file), \
     bukan sekadar klaim. Jangan mengarang isi file atau hasil perintah. \
     Untuk info terbaru / dari internet gunakan web_search lalu read_page pada \
     hasil yang relevan, dan sebutkan sumber URL-nya."
        .into()
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Provider {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub api_key: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Settings {
    /// Profil provider OpenAI-compatible — KOSONG dari awal, ditambah manual oleh pengguna
    #[serde(default)]
    pub providers: Vec<Provider>,
    #[serde(default)]
    pub active_provider: usize,
    #[serde(default = "default_base_url")]
    pub base_url: String,
    #[serde(default = "default_model")]
    pub model: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub workspace: String,
    #[serde(default = "default_approval")]
    pub approval_mode: String, // ask | auto_read | full_auto
    #[serde(default = "default_max_steps")]
    pub max_steps: u32,
    #[serde(default = "default_temperature")]
    pub temperature: f64,
    #[serde(default = "default_timeout")]
    pub command_timeout: u64,
    #[serde(default = "default_prompt")]
    pub system_prompt: String,
    /// Web search embedded (internal, tidak ditampilkan di UI)
    #[serde(default = "default_search_url")]
    pub search_url: String,
    #[serde(default)]
    pub search_token: String,
    /// Auto-compact: ringkas konteks lama saat estimasi token mencapai batas ini.
    #[serde(default = "default_compact_threshold")]
    pub compact_threshold_tokens: u64,
}
pub const DEFAULT_COMPACT_THRESHOLD_TOKENS: u64 = 750_000;
fn default_compact_threshold() -> u64 { DEFAULT_COMPACT_THRESHOLD_TOKENS }
fn default_base_url() -> String { DEFAULT_BASE_URL.into() }
fn default_model() -> String { DEFAULT_MODEL.into() }
fn default_approval() -> String { "ask".into() }
/// Langkah agent TANPA BATAS (Sean: harus jalan terus berapa pun langkahnya).
/// Field max_steps dipertahankan hanya untuk kompatibilitas settings lama
/// dan diabaikan; Stop pengguna satu-satunya kontrol.
pub const DEFAULT_MAX_STEPS: u32 = 0;
fn default_max_steps() -> u32 { DEFAULT_MAX_STEPS }
fn default_temperature() -> f64 { 0.3 }
fn default_timeout() -> u64 { 180 }

impl Default for Settings {
    fn default() -> Self {
        Settings {
            providers: vec![],
            active_provider: 0,
            base_url: default_base_url(),
            model: default_model(),
            api_key: String::new(),
            workspace: String::new(),
            approval_mode: default_approval(),
            max_steps: default_max_steps(),
            temperature: default_temperature(),
            command_timeout: default_timeout(),
            system_prompt: default_prompt(),
            search_url: default_search_url(),
            search_token: default_search_token(),
            compact_threshold_tokens: default_compact_threshold(),
        }
    }
}

impl Settings {
    pub fn load_from(path: &Path) -> Settings {
        let mut s: Settings = std::fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        s.api_key = unprotect_secret(&s.api_key);
        s.search_token = unprotect_secret(&s.search_token);
        if s.search_url.trim().is_empty() { s.search_url = embedded_search_url(); }
        if s.search_token.trim().is_empty() { s.search_token = embedded_search_token(); }
        // tanpa batas langkah: nilai lama apa pun (25/500/dll) diabaikan.
        s.max_steps = 0;
        for p in &mut s.providers {
            p.api_key = unprotect_secret(&p.api_key);
        }
        s.migrate_providers();
        s
    }

    /// TANPA preset: providers kosong tetap kosong sampai pengguna
    /// menambah manual lewat Settings (+ Tambah). Tidak ada provider,
    /// Base URL, model, atau API key bawaan.
    pub fn migrate_providers(&mut self) {
        if self.active_provider >= self.providers.len() {
            self.active_provider = 0;
        }
        self.sync_legacy();
    }

    /// base_url/model/api_key lama selalu mencerminkan provider aktif (kompatibel v1).
    pub fn sync_legacy(&mut self) {
        if let Some(p) = self.providers.get(self.active_provider) {
            self.base_url = p.base_url.clone();
            self.model = p.model.clone();
            self.api_key = p.api_key.clone();
        } else {
            self.base_url = String::new();
            self.model = String::new();
            self.api_key = String::new();
        }
    }

    pub fn active(&self) -> Provider {
        self.providers.get(self.active_provider).cloned().unwrap_or(Provider {
            name: String::new(),
            base_url: self.base_url.clone(),
            model: self.model.clone(),
            api_key: self.api_key.clone(),
        })
    }
    pub fn load() -> Settings { Self::load_from(&app_data_dir().join("settings.json")) }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() { std::fs::create_dir_all(parent)?; }
        let mut raw = self.clone();
        raw.api_key = protect_secret(&self.api_key);
        if raw.search_url == embedded_search_url() { raw.search_url = String::new(); }
        raw.search_token = if self.search_token == embedded_search_token() {
            String::new()
        } else { protect_secret(&self.search_token) };
        for p in &mut raw.providers {
            p.api_key = protect_secret(&p.api_key);
        }
        std::fs::write(path, serde_json::to_string_pretty(&raw).unwrap_or_default())
    }
    pub fn save(&self) -> std::io::Result<()> { self.save_to(&app_data_dir().join("settings.json")) }
}

// ------------------------------------------------------------------ Chats
#[derive(Clone, Serialize, Deserialize)]
pub struct Chat {
    #[serde(default = "new_id")]
    pub id: String,
    #[serde(default = "default_title")]
    pub title: String,
    #[serde(default = "now_secs")]
    pub created_at: f64,
    #[serde(default = "now_secs")]
    pub updated_at: f64,
    /// display messages: {role: user|assistant|tool|error, text, meta}
    #[serde(default)]
    pub messages: Vec<Value>,
    /// raw API messages (system excluded)
    #[serde(default)]
    pub api_messages: Vec<Value>,
    /// idle | running | interrupted | error | done — untuk tombol Resume.
    /// "running" yang tertinggal saat app dibuka = app mati di tengah tugas.
    #[serde(default)]
    pub run_state: String,
    /// tugas terakhir user (ditampilkan di bar Resume)
    #[serde(default)]
    pub last_task: String,
}
fn default_title() -> String { "Chat baru".into() }

impl Chat {
    pub fn new() -> Chat {
        Chat { id: new_id(), title: default_title(), created_at: now_secs(), updated_at: now_secs(), messages: vec![], api_messages: vec![], run_state: String::new(), last_task: String::new() }
    }
}

pub struct ChatStore {
    pub path: PathBuf,
    pub chats: Vec<Chat>,
}

impl ChatStore {
    pub fn load_from(path: PathBuf) -> ChatStore {
        let chats = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str::<Vec<Chat>>(&t).ok())
            .unwrap_or_default();
        ChatStore { path, chats }
    }
    pub fn load() -> ChatStore { Self::load_from(app_data_dir().join("chats.json")) }

    pub fn save(&self) {
        if let Some(parent) = self.path.parent() { let _ = std::fs::create_dir_all(parent); }
        let tmp = self.path.with_extension("tmp");
        if std::fs::write(&tmp, serde_json::to_string(&self.chats).unwrap_or_default()).is_ok() {
            let _ = std::fs::rename(&tmp, &self.path);
        }
    }
    pub fn new_chat(&mut self) -> Chat {
        let chat = Chat::new();
        self.chats.insert(0, chat.clone());
        self.save();
        chat
    }
    pub fn get(&self, id: &str) -> Option<&Chat> { self.chats.iter().find(|c| c.id == id) }
    pub fn get_mut(&mut self, id: &str) -> Option<&mut Chat> { self.chats.iter_mut().find(|c| c.id == id) }
    pub fn delete(&mut self, id: &str) {
        self.chats.retain(|c| c.id != id);
        self.save();
    }
    pub fn touch(&mut self, id: &str) {
        if let Some(c) = self.get_mut(id) { c.updated_at = now_secs(); }
        self.chats.sort_by(|a, b| b.updated_at.partial_cmp(&a.updated_at).unwrap_or(std::cmp::Ordering::Equal));
        self.save();
    }
}

// ------------------------------------------------------------------ Skills
/// Skill = instruksi tambahan (format SKILL.md) yang disuntikkan ke system
/// prompt saat aktif. Built-in tidak bisa dihapus; custom bisa tambah/import/edit.
#[derive(Clone, Serialize, Deserialize)]
pub struct Skill {
    #[serde(default = "new_id")]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub builtin: bool,
}

pub fn builtin_skills() -> Vec<Skill> {
    // Tanpa skill bawaan — semua skill ditambah manual oleh pengguna.
    vec![]
}

/// Parse SKILL.md: frontmatter YAML sederhana (name:/description:) + isi markdown.
/// Tanpa frontmatter: nama dari heading pertama, deskripsi dari baris isi pertama.
pub fn parse_skill_md(text: &str, fallback_name: &str) -> Skill {
    let mut name = String::new();
    let mut description = String::new();
    let mut body = text.trim().to_string();
    let normalized = text.replace("\r\n", "\n");
    if let Some(rest) = normalized.trim_start().strip_prefix("---\n") {
        if let Some(end) = rest.find("\n---") {
            for line in rest[..end].lines() {
                if let Some((k, v)) = line.split_once(':') {
                    let v = v.trim().trim_matches('"').trim_matches('\'').trim();
                    match k.trim().to_lowercase().as_str() {
                        "name" => name = v.to_string(),
                        "description" => description = v.to_string(),
                        _ => {}
                    }
                }
            }
            let after = &rest[end + 4..];
            body = after.trim_start_matches(['\n', '\r']).trim().to_string();
        }
    }
    if name.is_empty() {
        name = body.lines()
            .find_map(|l| l.trim().strip_prefix('#').map(|h| h.trim().trim_start_matches('#').trim().to_string()))
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| fallback_name.trim().to_string());
    }
    if name.is_empty() { name = "Skill baru".into(); }
    if description.is_empty() {
        description = body.lines().map(|l| l.trim())
            .find(|l| !l.is_empty() && !l.starts_with('#'))
            .unwrap_or("").chars().take(140).collect();
    }
    Skill { id: new_id(), name, description, content: body, enabled: true, builtin: false }
}

pub struct SkillStore {
    pub path: PathBuf,
    pub skills: Vec<Skill>,
}

impl SkillStore {
    pub fn load_from(path: PathBuf) -> SkillStore {
        let saved: Vec<Skill> = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        // Built-in selalu versi terbaru dari app; status enabled mengikuti simpanan.
        let mut skills: Vec<Skill> = builtin_skills().into_iter().map(|mut b| {
            if let Some(s) = saved.iter().find(|s| s.id == b.id) { b.enabled = s.enabled; }
            b
        }).collect();
        for s in saved.into_iter().filter(|s| !s.builtin) {
            skills.push(s);
        }
        SkillStore { path, skills }
    }
    pub fn load() -> SkillStore { Self::load_from(app_data_dir().join("skills.json")) }

    pub fn save(&self) {
        if let Some(parent) = self.path.parent() { let _ = std::fs::create_dir_all(parent); }
        let tmp = self.path.with_extension("tmp");
        if std::fs::write(&tmp, serde_json::to_string_pretty(&self.skills).unwrap_or_default()).is_ok() {
            let _ = std::fs::rename(&tmp, &self.path);
        }
    }

    /// Tambah/ubah skill custom. Built-in hanya boleh diubah status enabled-nya.
    pub fn upsert(&mut self, mut skill: Skill) -> Skill {
        if let Some(existing) = self.skills.iter_mut().find(|s| s.id == skill.id) {
            if existing.builtin {
                existing.enabled = skill.enabled;
                let out = existing.clone();
                self.save();
                return out;
            }
            skill.builtin = false;
            *existing = skill.clone();
            self.save();
            return skill;
        }
        if skill.id.is_empty() { skill.id = new_id(); }
        skill.builtin = false;
        self.skills.push(skill.clone());
        self.save();
        skill
    }

    pub fn set_enabled(&mut self, id: &str, enabled: bool) -> bool {
        if let Some(s) = self.skills.iter_mut().find(|s| s.id == id) {
            s.enabled = enabled;
            self.save();
            return true;
        }
        false
    }

    pub fn delete(&mut self, id: &str) -> bool {
        let before = self.skills.len();
        self.skills.retain(|s| s.id != id || s.builtin);
        let changed = self.skills.len() != before;
        if changed { self.save(); }
        changed
    }

    /// Teks skill aktif untuk disuntikkan ke system prompt (dibatasi ukurannya).
    pub fn enabled_prompt(&self) -> String {
        let mut out = String::new();
        for s in self.skills.iter().filter(|s| s.enabled && !s.content.trim().is_empty()) {
            let chunk = format!("\n\n### Skill: {}\n{}", s.name, clip(s.content.trim(), 3000));
            if out.len() + chunk.len() > 12_000 { break; }
            out.push_str(&chunk);
        }
        if out.is_empty() { String::new() }
        else { format!("\n\n## Skills aktif (ikuti instruksi ini){}", out) }
    }
}

// ------------------------------------------------------------------ Explorer
/// Panel file explorer workspace (v2.4): list satu level (lazy per folder),
/// cari nama file rekursif, dan preview isi file. Semua path relatif terhadap
/// workspace dan dikurung di dalamnya (symlink keluar ditolak).

fn strip_verbatim(p: &Path) -> PathBuf {
    PathBuf::from(p.to_string_lossy().replace("\\\\?\\", ""))
}

/// Resolve path relatif/absolut ke dalam workspace; tolak yang keluar.
pub fn resolve_in_workspace(workspace: &Path, path: &str) -> Result<PathBuf, String> {
    let ws_raw = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let ws = strip_verbatim(&ws_raw);
    let p = PathBuf::from(path);
    let joined = if p.is_absolute() { p } else { ws.join(p) };
    let canon = match std::fs::canonicalize(&joined) {
        Ok(c) => strip_verbatim(&c),
        Err(_) => {
            // file belum ada (write_file): canonicalize parent-nya
            let parent = joined.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| ws.clone());
            let cparent = std::fs::canonicalize(&parent)
                .map(|c| strip_verbatim(&c)).unwrap_or(parent);
            match joined.file_name() {
                Some(name) => cparent.join(name),
                None => cparent,
            }
        }
    };
    if canon != ws && !canon.starts_with(&ws) {
        return Err(format!("Path di luar workspace ditolak: {}", path));
    }
    Ok(canon)
}

fn rel_slash(workspace: &Path, p: &Path) -> String {
    let ws = strip_verbatim(&std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf()));
    let p = strip_verbatim(p);
    p.strip_prefix(&ws).unwrap_or(&p).to_string_lossy().replace('\\', "/")
}

fn entry_json(workspace: &Path, p: &Path) -> Value {
    let is_dir = p.is_dir();
    let size = if is_dir { 0 } else { std::fs::metadata(p).map(|m| m.len()).unwrap_or(0) };
    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = if is_dir { String::new() } else {
        p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
    };
    json!({
        "name": name,
        "path": rel_slash(workspace, p),
        "is_dir": is_dir,
        "size": size,
        "ext": ext,
    })
}

/// Daftar isi satu folder (relatif workspace, "" = root). Folder dulu, lalu
/// file, urut nama. Dibatasi 1000 entri supaya folder raksasa tidak hang.
pub fn explorer_list(workspace: &Path, rel: &str) -> Result<Value, String> {
    let dir = resolve_in_workspace(workspace, if rel.is_empty() { "." } else { rel })?;
    if !dir.is_dir() {
        return Err(format!("Folder tidak ada: {}", rel));
    }
    let mut dirs: Vec<PathBuf> = vec![];
    let mut files: Vec<PathBuf> = vec![];
    let rd = std::fs::read_dir(&dir).map_err(|e| e.to_string())?;
    for entry in rd.filter_map(|e| e.ok()) {
        let p = entry.path();
        // symlink ke luar workspace tidak ditampilkan sama sekali
        let rel_p = rel_slash(workspace, &p);
        if resolve_in_workspace(workspace, &rel_p).is_err() { continue; }
        if p.is_dir() { dirs.push(p); } else { files.push(p); }
    }
    let by_name = |a: &PathBuf, b: &PathBuf| {
        a.file_name().unwrap_or_default().to_string_lossy().to_lowercase()
            .cmp(&b.file_name().unwrap_or_default().to_string_lossy().to_lowercase())
    };
    dirs.sort_by(by_name);
    files.sort_by(by_name);
    let total_dirs = dirs.len();
    let total_files = files.len();
    let mut entries: Vec<Value> = dirs.iter().chain(files.iter())
        .take(1000).map(|p| entry_json(workspace, p)).collect();
    let truncated = total_dirs + total_files > entries.len();
    entries.shrink_to_fit();
    Ok(json!({
        "path": rel_slash(workspace, &dir),
        "entries": entries,
        "dirs": total_dirs,
        "files": total_files,
        "truncated": truncated,
    }))
}

/// Cari file/folder berdasarkan nama (substring, case-insensitive) rekursif.
/// Folder berat (node_modules, target, .git, ...) dilewati; maks 200 hasil.
pub fn explorer_search(workspace: &Path, query: &str) -> Result<Value, String> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Ok(json!({"query": query, "results": [], "truncated": false}));
    }
    let root = resolve_in_workspace(workspace, ".")?;
    let skip: HashSet<&str> = SKIP_DIRS.iter().cloned().collect();
    let mut results: Vec<Value> = vec![];
    let mut truncated = false;
    let mut stack = vec![root];
    let mut visited = 0usize;
    'outer: while let Some(dir) = stack.pop() {
        let rd = match std::fs::read_dir(&dir) { Ok(r) => r, Err(_) => continue };
        let mut children: Vec<PathBuf> = rd.filter_map(|e| e.ok()).map(|e| e.path()).collect();
        children.sort_by_key(|p| p.file_name().unwrap_or_default().to_string_lossy().to_lowercase());
        for p in children {
            visited += 1;
            if visited > 60_000 { truncated = true; break 'outer; }
            let name = p.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
            let is_dir = p.is_dir();
            if name.contains(&q) {
                let rel_p = rel_slash(workspace, &p);
                if resolve_in_workspace(workspace, &rel_p).is_ok() {
                    results.push(entry_json(workspace, &p));
                    if results.len() >= 200 { truncated = true; break 'outer; }
                }
            }
            if is_dir && !skip.contains(name.as_str()) {
                stack.push(p);
            }
        }
    }
    results.sort_by_key(|v| {
        (!v["is_dir"].as_bool().unwrap_or(false),
         v["path"].as_str().unwrap_or("").to_lowercase())
    });
    Ok(json!({"query": query, "results": results, "truncated": truncated}))
}

const PREVIEW_MAX_CHARS: usize = 120_000;
const PREVIEW_IMAGE_MAX: u64 = 4_000_000;

/// Preview satu file: teks (dibatasi), gambar (data URL, maks 4 MB), atau
/// keterangan biner. Tidak pernah membaca di luar workspace.
pub fn explorer_read(workspace: &Path, rel: &str) -> Result<Value, String> {
    use base64::Engine;
    let p = resolve_in_workspace(workspace, rel)?;
    if !p.is_file() {
        return Err(format!("File tidak ada: {}", rel));
    }
    let size = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
    let ext = p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let base = json!({
        "name": name, "path": rel_slash(workspace, &p), "size": size, "ext": ext,
    });
    let mime = match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "bmp" => Some("image/bmp"),
        "ico" => Some("image/x-icon"),
        "svg" => Some("image/svg+xml"),
        _ => None,
    };
    if let Some(mime) = mime {
        if size > PREVIEW_IMAGE_MAX {
            let mut v = base;
            v["kind"] = json!("binary");
            v["note"] = json!("Gambar terlalu besar untuk preview (maks 4 MB).");
            return Ok(v);
        }
        let data = std::fs::read(&p).map_err(|e| e.to_string())?;
        let mut v = base;
        v["kind"] = json!("image");
        v["data_url"] = json!(format!("data:{};base64,{}",
            mime, base64::engine::general_purpose::STANDARD.encode(&data)));
        return Ok(v);
    }
    // baca secukupnya saja untuk preview teks
    let mut buf = vec![0u8; (size.min(2_000_000)) as usize];
    let read = {
        let mut f = std::fs::File::open(&p).map_err(|e| e.to_string())?;
        let mut done = 0;
        while done < buf.len() {
            match f.read(&mut buf[done..]) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(e) => return Err(e.to_string()),
            }
        }
        done
    };
    buf.truncate(read);
    if buf.iter().take(8192).any(|b| *b == 0) {
        let mut v = base;
        v["kind"] = json!("binary");
        v["note"] = json!("File biner, isi tidak ditampilkan.");
        return Ok(v);
    }
    let text = String::from_utf8_lossy(&buf).into_owned();
    let total_chars = text.chars().count();
    let truncated = total_chars > PREVIEW_MAX_CHARS || size > buf.len() as u64;
    let shown: String = text.chars().take(PREVIEW_MAX_CHARS).collect();
    let lines = shown.lines().count();
    let mut v = base;
    v["kind"] = json!("text");
    v["content"] = json!(shown);
    v["lines"] = json!(lines);
    v["truncated"] = json!(truncated);
    Ok(v)
}

// ------------------------------------------------- operasi file explorer
/// Nama baru dari menu klik-kanan: satu komponen saja, tanpa pemisah path.
fn valid_entry_name(name: &str) -> Result<String, String> {
    let n = name.trim();
    if n.is_empty() || n == "." || n == ".."
        || n.contains('/') || n.contains('\\')
        || n.chars().any(|c| "<>:\"|?*".contains(c) || (c as u32) < 32)
        || n.ends_with('.') || n.ends_with(' ')
    {
        return Err(format!("Nama tidak valid: {}", name));
    }
    Ok(n.to_string())
}

fn ws_root(workspace: &Path) -> PathBuf {
    strip_verbatim(&std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf()))
}

/// Rename file/folder di dalam workspace. Root workspace tidak bisa di-rename.
pub fn explorer_rename(workspace: &Path, rel: &str, new_name: &str) -> Result<Value, String> {
    let name = valid_entry_name(new_name)?;
    let src = resolve_in_workspace(workspace, rel)?;
    if src == ws_root(workspace) {
        return Err("Folder workspace tidak bisa di-rename bolo.".into());
    }
    if !src.exists() {
        return Err(format!("Tidak ada: {}", rel));
    }
    let parent = src.parent().ok_or("Path tidak valid")?.to_path_buf();
    let dst = resolve_in_workspace(workspace, &rel_slash(workspace, &parent.join(&name)))?;
    if dst == src {
        return Ok(json!({"path": rel_slash(workspace, &src)}));
    }
    if dst.exists() {
        return Err(format!("Nama sudah dipakai: {}", name));
    }
    std::fs::rename(&src, &dst).map_err(|e| format!("Gagal rename: {}", e))?;
    Ok(json!({"path": rel_slash(workspace, &dst)}))
}

/// Hapus file/folder (rekursif untuk folder) di dalam workspace.
/// Root workspace tidak pernah bisa dihapus dari sini.
pub fn explorer_delete(workspace: &Path, rel: &str) -> Result<Value, String> {
    if rel.trim().is_empty() || rel.trim() == "." {
        return Err("Folder workspace tidak bisa dihapus bolo.".into());
    }
    let p = resolve_in_workspace(workspace, rel)?;
    if p == ws_root(workspace) {
        return Err("Folder workspace tidak bisa dihapus bolo.".into());
    }
    if !p.exists() && std::fs::symlink_metadata(&p).is_err() {
        return Err(format!("Tidak ada: {}", rel));
    }
    if p.is_dir() && !p.is_symlink() {
        std::fs::remove_dir_all(&p).map_err(|e| format!("Gagal hapus folder: {}", e))?;
    } else {
        std::fs::remove_file(&p).map_err(|e| format!("Gagal hapus file: {}", e))?;
    }
    Ok(json!({"path": rel}))
}

/// Buat file kosong / folder baru di dalam folder `parent_rel` ("" = root).
pub fn explorer_create(workspace: &Path, parent_rel: &str, name: &str, is_dir: bool)
    -> Result<Value, String>
{
    let name = valid_entry_name(name)?;
    let parent = resolve_in_workspace(workspace,
        if parent_rel.trim().is_empty() { "." } else { parent_rel })?;
    if !parent.is_dir() {
        return Err(format!("Folder tujuan tidak ada: {}", parent_rel));
    }
    let dst = resolve_in_workspace(workspace, &rel_slash(workspace, &parent.join(&name)))?;
    if dst.exists() {
        return Err(format!("Nama sudah dipakai: {}", name));
    }
    if is_dir {
        std::fs::create_dir(&dst).map_err(|e| format!("Gagal buat folder: {}", e))?;
    } else {
        std::fs::OpenOptions::new().write(true).create_new(true).open(&dst)
            .map_err(|e| format!("Gagal buat file: {}", e))?;
    }
    Ok(json!({"path": rel_slash(workspace, &dst)}))
}

// ------------------------------------------------------------------ Tools
pub fn tool_defs() -> Value {
    json!([
        {"type":"function","function":{"name":"run_command","description":"Run a shell command in the workspace (PowerShell on Windows, bash elsewhere). Returns exit code and combined output.","parameters":{"type":"object","properties":{"command":{"type":"string","description":"Command to run"}},"required":["command"]}}},
        {"type":"function","function":{"name":"read_file","description":"Read a text file inside the workspace.","parameters":{"type":"object","properties":{"path":{"type":"string"},"max_chars":{"type":"integer","default":8000}},"required":["path"]}}},
        {"type":"function","function":{"name":"write_file","description":"Create or overwrite a text file inside the workspace.","parameters":{"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"]}}},
        {"type":"function","function":{"name":"list_dir","description":"List files/folders inside the workspace.","parameters":{"type":"object","properties":{"path":{"type":"string","default":"."}}}}},
        {"type":"function","function":{"name":"web_search","description":"Search the web. Returns ranked results with title, URL and snippet. Use for current/external information.","parameters":{"type":"object","properties":{"query":{"type":"string"},"max_results":{"type":"integer","default":5}},"required":["query"]}}},
        {"type":"function","function":{"name":"read_page","description":"Read a web page (URL from web_search) as markdown text.","parameters":{"type":"object","properties":{"url":{"type":"string"},"max_chars":{"type":"integer","default":6000}},"required":["url"]}}},
        {"type":"function","function":{"name":"adb_devices","description":"List Android devices connected via adb (USB/wireless) with serial, state and model. Use before adb_logcat.","parameters":{"type":"object","properties":{}}}},
        {"type":"function","function":{"name":"adb_logcat","description":"Read recent Android logcat from a connected adb device (snapshot, not live stream). Filter by app package (resolved to PID), tag and/or minimum level. Use to debug crashes/errors on the phone.","parameters":{"type":"object","properties":{"serial":{"type":"string","description":"Device serial from adb_devices; omit if only one device"},"package":{"type":"string","description":"App package name, e.g. com.gojek.partner"},"tag":{"type":"string","description":"Log tag filter"},"level":{"type":"string","enum":["V","D","I","W","E","F"],"description":"Minimum level: V verbose, D debug, I info, W warning, E error, F fatal"},"search":{"type":"string","description":"Only lines containing this text (case-insensitive)"},"lines":{"type":"integer","default":300,"description":"How many recent lines to fetch (max 5000)"}}}}},
        {"type":"function","function":{"name":"search_files","description":"Search text inside workspace files (plain substring, case-insensitive).","parameters":{"type":"object","properties":{"query":{"type":"string"},"path":{"type":"string","default":"."}},"required":["query"]}}}
    ])
}

const READ_TOOLS: &[&str] = &["read_file", "list_dir", "search_files", "web_search", "read_page", "adb_devices", "adb_logcat"];

fn clip(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit { return text.to_string(); }
    let cut: String = text.chars().take(limit).collect();
    format!("{}\n... [dipotong, total {} karakter]", cut, text.chars().count())
}

/// Potong tengah: simpan kepala (60%) + ekor (40%) + penanda jumlah yang
/// dibuang. Ekor penting untuk error/exit code di akhir output perintah.
pub fn clip_head_tail(text: &str, limit: usize) -> String {
    let total = text.chars().count();
    if total <= limit { return text.to_string(); }
    let marker = format!("\n... [{} karakter dipotong dari tengah; total {} karakter.         Untuk detail spesifik, cari/baca ulang bagian itu saja (grep/range), jangan dump ulang semuanya.] ...\n",
        total - limit, total);
    let budget = limit.saturating_sub(marker.chars().count());
    let head_n = budget * 3 / 5;
    let tail_n = budget - head_n;
    let head: String = text.chars().take(head_n).collect();
    let tail: String = text.chars().skip(total - tail_n).collect();
    format!("{}{}{}", head, marker, tail)
}

/// Versi hasil tool untuk dikirim ke model (terbatas). UI tetap menerima
/// hasil penuh dari executor (maks MAX_OUTPUT).
pub fn model_tool_result(result: &str) -> String {
    clip_head_tail(result, MODEL_TOOL_RESULT_MAX_CHARS)
}

/// Pangkas riwayat SEBELUM dikirim per request (salinan; riwayat tersimpan
/// tidak diubah): hasil tool lama -> ringkas 600 karakter, argumen
/// tool_call raksasa (isi write_file) -> dipotong, dan total payload
/// dibatasi REQUEST_HISTORY_MAX_CHARS dengan memangkas yang tertua dulu.
/// 8 pesan terakhir dipertahankan lebih utuh. Struktur tool_call/tool
/// tidak diubah (tidak ada pesan yang dibuang) supaya pairing tetap valid.
/// Bersihkan riwayat dari tool_call korup (function.name kosong/hilang,
/// id kosong, arguments bukan string, field `index` sisa delta, tool_call
/// tanpa hasil, hasil tool yatim). Riwayat lama yang sudah terlanjur korup
/// (mis. delta provider tanpa index) sembuh sendiri di sini,
/// bukan dikirim ulang ke provider sampai error 400 terus-menerus.
/// Hasil tool yatim diubah jadi pesan user supaya informasinya tidak hilang.
pub fn sanitize_history(messages: &[Value]) -> Vec<Value> {
    use std::collections::HashSet;
    // id yang punya hasil tool di riwayat
    let mut result_ids: HashSet<String> = HashSet::new();
    for m in messages {
        if m["role"].as_str() == Some("tool") {
            if let Some(id) = m["tool_call_id"].as_str() {
                if !id.is_empty() { result_ids.insert(id.to_string()); }
            }
        }
    }
    let mut valid_ids: HashSet<String> = HashSet::new();
    let mut out: Vec<Value> = Vec::with_capacity(messages.len());
    for (i, m) in messages.iter().enumerate() {
        let mut m = m.clone();
        if m["role"].as_str() == Some("assistant") {
            if let Some(calls) = m["tool_calls"].as_array().cloned() {
                let mut kept: Vec<Value> = Vec::new();
                for (j, call) in calls.iter().enumerate() {
                    let name = call["function"]["name"].as_str().unwrap_or("").trim().to_string();
                    if name.is_empty() { continue; }
                    let mut id = call["id"].as_str().unwrap_or("").to_string();
                    if id.is_empty() { id = format!("call_{}_{}", i, j); }
                    // tool_call tanpa hasil (crash/Stop di tengah) bikin
                    // provider menolak request berikutnya; buang call-nya.
                    if !result_ids.contains(&id) { continue; }
                    let args = match &call["function"]["arguments"] {
                        Value::String(s) if !s.trim().is_empty() => s.clone(),
                        Value::String(_) => "{}".to_string(),
                        Value::Null => "{}".to_string(),
                        other => other.to_string(),
                    };
                    valid_ids.insert(id.clone());
                    kept.push(json!({"id": id, "type": "function",
                        "function": {"name": name, "arguments": args}}));
                }
                if kept.is_empty() {
                    if let Some(obj) = m.as_object_mut() { obj.remove("tool_calls"); }
                } else {
                    m["tool_calls"] = json!(kept);
                }
            }
            if m["content"].is_null() { m["content"] = json!(""); }
            out.push(m);
        } else if m["role"].as_str() == Some("tool") {
            let id = m["tool_call_id"].as_str().unwrap_or("");
            if valid_ids.contains(id) {
                if !m["content"].is_string() {
                    m["content"] = json!(m["content"].to_string());
                }
                out.push(m);
            } else {
                let c = m["content"].as_str().map(|s| s.to_string())
                    .unwrap_or_else(|| m["content"].to_string());
                out.push(json!({"role": "user",
                    "content": format!("[Hasil tool sebelumnya]\n{}", c)}));
            }
        } else {
            out.push(m);
        }
    }
    out
}

pub fn prune_history_for_request(messages: &[Value]) -> Vec<Value> {
    let sanitized = sanitize_history(messages);
    let messages: &[Value] = &sanitized;
    let n = messages.len();
    let mut out: Vec<Value> = messages.iter().enumerate().map(|(i, m)| {
        let mut m = m.clone();
        let recent = i + 8 >= n;
        if let Some(c) = m["content"].as_str().map(|s| s.to_string()) {
            let role = m["role"].as_str().unwrap_or("");
            let limit = match role {
                "tool" if !recent => 1_200,
                "tool" => MODEL_TOOL_RESULT_MAX_CHARS,
                "user" if !recent && c.starts_with("Hasil tool ") => 1_200,
                _ if !recent => 4_000,
                _ => usize::MAX,
            };
            if c.chars().count() > limit {
                m["content"] = json!(clip_head_tail(&c, limit));
            }
        }
        if let Some(calls) = m["tool_calls"].as_array_mut() {
            for call in calls.iter_mut() {
                if let Some(a) = call["function"]["arguments"].as_str().map(|s| s.to_string()) {
                    let limit = if recent { 4_000 } else { 1_000 };
                    if a.chars().count() > limit {
                        call["function"]["arguments"] = json!(clip_head_tail(&a, limit));
                    }
                }
            }
        }
        m
    }).collect();
    // anggaran total: pangkas konten tertua makin agresif sampai muat
    let total_chars = |v: &[Value]| v.iter()
        .map(|m| m["content"].as_str().map(|c| c.chars().count()).unwrap_or(0)
            + m["tool_calls"].to_string().chars().count())
        .sum::<usize>();
    let mut total = total_chars(&out);
    for limit in [2_000usize, 800, 300] {
        if total <= REQUEST_HISTORY_MAX_CHARS { break; }
        for (i, m) in out.iter_mut().enumerate() {
            if total <= REQUEST_HISTORY_MAX_CHARS { break; }
            if i + 4 >= n { break; } // 4 terakhir jangan disentuh tahap ini
            if let Some(c) = m["content"].as_str().map(|s| s.to_string()) {
                let before = c.chars().count();
                if before > limit {
                    let clipped = clip_head_tail(&c, limit);
                    total -= before - clipped.chars().count();
                    m["content"] = json!(clipped);
                }
            }
        }
    }
    out
}

pub type ApproveFn = Arc<dyn Fn(&str, &Value) -> bool + Send + Sync>;

pub struct ToolExecutor {
    pub workspace: PathBuf,
    pub approval_mode: String,
    pub approve: Option<ApproveFn>,
    pub stop: Arc<AtomicBool>,
    pub command_timeout: u64,
    pub search_url: String,
    pub search_token: String,
    child_pid: Arc<Mutex<Option<u32>>>,
}

impl ToolExecutor {
    pub fn new(workspace: &str, approval_mode: &str, approve: Option<ApproveFn>,
               stop: Arc<AtomicBool>, command_timeout: u64) -> ToolExecutor {
        let ws = PathBuf::from(workspace);
        let ws = std::fs::canonicalize(&ws).unwrap_or(ws);
        ToolExecutor { workspace: ws, approval_mode: approval_mode.into(), approve, stop, command_timeout, search_url: default_search_url(), search_token: default_search_token(), child_pid: Arc::new(Mutex::new(None)) }
    }

    pub fn stop_now(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(pid) = *self.child_pid.lock().unwrap() {
            kill_process_tree(pid);
        }
    }

    fn resolve(&self, path: &str) -> Result<PathBuf, String> {
        resolve_in_workspace(&self.workspace, path)
    }

    fn needs_approval(&self, name: &str) -> bool {
        match self.approval_mode.as_str() {
            "full_auto" => false,
            "auto_read" => !READ_TOOLS.contains(&name),
            _ => true,
        }
    }

    pub fn execute(&self, name: &str, args: &Value) -> String {
        if self.stop.load(Ordering::SeqCst) { return "Dibatalkan pengguna.".into(); }
        if self.needs_approval(name) {
            if let Some(approve) = &self.approve {
                if !approve(name, args) {
                    return "Ditolak pengguna. Jangan jalankan tool ini; tanyakan alternatif atau berhenti.".into();
                }
            }
        }
        let result = match name {
            "run_command" => self.tool_run_command(args["command"].as_str().unwrap_or("")),
            "read_file" => self.tool_read_file(args["path"].as_str().unwrap_or(""), args["max_chars"].as_u64().unwrap_or(8000) as usize),
            "write_file" => self.tool_write_file(args["path"].as_str().unwrap_or(""), args["content"].as_str().unwrap_or("")),
            "list_dir" => self.tool_list_dir(args["path"].as_str().unwrap_or(".")),
            "search_files" => self.tool_search_files(args["query"].as_str().unwrap_or(""), args["path"].as_str().unwrap_or(".")),
            "web_search" => self.tool_web_search(args["query"].as_str().unwrap_or(""), args["max_results"].as_u64().unwrap_or(5) as usize),
            "adb_devices" => self.tool_adb_devices(),
            "adb_logcat" => self.tool_adb_logcat(args),
            "read_page" => self.tool_read_page(args["url"].as_str().unwrap_or(""), args["max_chars"].as_u64().unwrap_or(6000) as usize),
            _ => Err(format!("Tool tidak dikenal: {}", name)),
        };
        match result {
            Ok(s) => clip(&s, MAX_OUTPUT),
            Err(e) => format!("Error {}: {}", name, e),
        }
    }

    fn search_get(&self, path: &str, params: &[(&str, &str)]) -> Result<Value, String> {
        if self.search_token.trim().is_empty() {
            return Err("Web search belum tersedia di build ini.".into());
        }
        let base = self.search_url.trim().trim_end_matches('/').to_string();
        let url = format!("{}{}", base, path);
        let token = self.search_token.trim().to_string();
        let params: Vec<(String, String)> = params.iter()
            .map(|(k, v)| (k.to_string(), v.to_string())).collect();
        // cancellable: Stop langsung memutus tunggu HTTP web search
        let call = run_cancellable(&self.stop, move || {
            let agent = ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(15))
                .timeout_read(Duration::from_secs(90))
                .build();
            let mut req = agent.get(&url)
                .set("Authorization", &format!("Bearer {}", token));
            for (k, v) in &params { req = req.query(k, v); }
            Ok(req.call())
        });
        let call = match call {
            Ok(c) => c,
            Err(e) if e == CANCELLED => return Err("Dibatalkan pengguna.".into()),
            Err(e) => return Err(e),
        };
        match call {
            Ok(resp) => resp.into_json::<Value>().map_err(|e| format!("Respons web search tidak valid: {}", e)),
            Err(ureq::Error::Status(401, _)) => Err("Web search ditolak server (401).".into()),
            Err(ureq::Error::Status(code, resp)) => Err(format!("Web search HTTP {}: {}", code, resp.into_string().unwrap_or_default().chars().take(200).collect::<String>())),
            Err(e) => Err(format!("Tidak bisa menghubungi web search: {}", e)),
        }
    }

    fn tool_web_search(&self, query: &str, max_results: usize) -> Result<String, String> {
        if query.trim().is_empty() { return Err("query kosong".into()); }
        let n = max_results.clamp(1, 10).to_string();
        let data = self.search_get("/search", &[("q", query), ("format", "json"), ("max_results", &n)])?;
        let results = data["results"].as_array().cloned().unwrap_or_default();
        if results.is_empty() { return Ok(format!("Tidak ada hasil untuk: {}", query)); }
        let mut out = format!("Hasil web_search: {}\n", query);
        for (i, r) in results.iter().enumerate() {
            out.push_str(&format!("\n{}. {}\n   {}\n   {}\n", i + 1,
                r["title"].as_str().unwrap_or(""),
                r["url"].as_str().unwrap_or(""),
                r["content"].as_str().unwrap_or("").chars().take(300).collect::<String>()));
        }
        Ok(out)
    }

    fn tool_read_page(&self, url: &str, max_chars: usize) -> Result<String, String> {
        if !url.starts_with("http") { return Err("URL harus http/https".into()); }
        let data = self.search_get("/scrape", &[("url", url), ("formats", "markdown")])?;
        let md = data["markdown"].as_str().unwrap_or("");
        if md.is_empty() { return Err(format!("Halaman tidak terbaca: {}", url)); }
        Ok(format!("Sumber: {}\nJudul: {}\n\n{}", url,
            data["title"].as_str().unwrap_or(""),
            md.chars().take(max_chars.clamp(500, 12_000)).collect::<String>()))
    }

    fn tool_run_command(&self, command: &str) -> Result<String, String> {
        let mut cmd = if cfg!(windows) {
            let mut c = Command::new("powershell");
            c.args(["-NoProfile", "-WindowStyle", "Hidden", "-ExecutionPolicy", "Bypass", "-Command", command]);
            c
        } else {
            let mut c = Command::new("bash");
            c.args(["-lc", command]);
            c
        };
        hide_child_window(&mut cmd);
        #[cfg(unix)]
        {
            // grup proses sendiri supaya Stop bisa membunuh seluruh pohon
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child: Child = cmd
            .current_dir(&self.workspace)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        *self.child_pid.lock().unwrap() = Some(child.id());

        // drain stdout+stderr on threads so pipes never block the child
        let mut out_pipe = child.stdout.take();
        let mut err_pipe = child.stderr.take();
        let (tx_out, rx_out) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            let mut s = String::new();
            if let Some(p) = out_pipe.as_mut() { let _ = p.read_to_string(&mut s); }
            let _ = tx_out.send(s);
        });
        let (tx_err, rx_err) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            let mut s = String::new();
            if let Some(p) = err_pipe.as_mut() { let _ = p.read_to_string(&mut s); }
            let _ = tx_err.send(s);
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(self.command_timeout);
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Some(st),
                Ok(None) => {
                    if self.stop.load(Ordering::SeqCst) {
                        kill_process_tree(child.id());
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                    if std::time::Instant::now() > deadline {
                        kill_process_tree(child.id());
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => return Err(e.to_string()),
            }
        };
        *self.child_pid.lock().unwrap() = None;
        // jangan join tanpa batas: cucu proses bisa memegang pipe sesudah
        // induknya dibunuh -> Stop ikut nyangkut. Tunggu maks 2 detik.
        let out = rx_out.recv_timeout(Duration::from_secs(2)).unwrap_or_default();
        let err = rx_err.recv_timeout(Duration::from_secs(2)).unwrap_or_default();
        if self.stop.load(Ordering::SeqCst) { return Ok("Perintah dihentikan pengguna.".into()); }
        match status {
            None => Ok(format!("Perintah timeout setelah {} detik dan dihentikan.", self.command_timeout)),
            Some(st) => {
                let combined = if err.is_empty() { out } else { format!("{}{}", out, err) };
                Ok(format!("exit_code={}\n{}", st.code().unwrap_or(-1),
                           if combined.is_empty() { "(tidak ada output)".into() } else { combined }))
            }
        }
    }


    fn tool_adb_devices(&self) -> Result<String, String> {
        let adb = find_adb().ok_or(ADB_NOT_FOUND)?;
        let out = self.run_capture(&adb, &["devices".into(), "-l".into()], 20)?;
        let devices = parse_adb_devices(&out);
        if devices.is_empty() {
            return Ok(format!("adb: {}\nTidak ada device terhubung. Colok USB + aktifkan USB debugging, atau adb connect <ip>:5555.", adb.display()));
        }
        let mut lines = vec![format!("adb: {}", adb.display())];
        for d in &devices {
            lines.push(format!("{}  {}  {}", d["serial"].as_str().unwrap_or(""),
                d["state"].as_str().unwrap_or(""), d["model"].as_str().unwrap_or("")));
        }
        Ok(lines.join("\n"))
    }

    fn tool_adb_logcat(&self, args: &Value) -> Result<String, String> {
        let adb = find_adb().ok_or(ADB_NOT_FOUND)?;
        let serial = args["serial"].as_str().unwrap_or("").trim().to_string();
        let package = args["package"].as_str().unwrap_or("").trim().to_string();
        let tag = args["tag"].as_str().unwrap_or("").trim().to_string();
        let level = args["level"].as_str().unwrap_or("").trim().to_string();
        let search = args["search"].as_str().unwrap_or("").trim().to_string();
        let lines = (args["lines"].as_u64().unwrap_or(300) as usize).clamp(10, 5000);
        let mut note = String::new();
        let mut pid: Option<String> = None;
        if !package.is_empty() {
            validate_adb_token(&package, "package")?;
            match adb_package_pid(&adb, &serial, &package) {
                Some(p) => pid = Some(p),
                None => note = format!("(package {} tidak sedang jalan / PID tidak ketemu, logcat tanpa filter PID)\n", package),
            }
        }
        let argv = build_logcat_args(&serial, Some(lines), true, &tag, &level, pid.as_deref())?;
        let out = self.run_capture(&adb, &argv, 60)?;
        let filtered: Vec<&str> = out.lines()
            .filter(|l| logcat_line_matches(l, &search))
            .collect();
        if filtered.is_empty() {
            return Ok(format!("{}Logcat kosong untuk filter ini ({} baris terakhir dicek).", note, lines));
        }
        Ok(format!("{}{}", note, filtered.join("\n")))
    }

    /// Jalankan proses anak (hidden window), tangkap output, hormati Stop
    /// (child_pid terdaftar supaya stop_now membunuhnya) + timeout.
    fn run_capture(&self, program: &Path, args: &[String], timeout_secs: u64) -> Result<String, String> {
        let mut cmd = Command::new(program);
        cmd.args(args);
        hide_child_window(&mut cmd);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
            .spawn().map_err(|e| format!("Gagal menjalankan {}: {}", program.display(), e))?;
        *self.child_pid.lock().unwrap() = Some(child.id());
        let mut out_pipe = child.stdout.take();
        let mut err_pipe = child.stderr.take();
        let (tx_out, rx_out) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            let mut s = String::new();
            if let Some(p) = out_pipe.as_mut() { let _ = p.read_to_string(&mut s); }
            let _ = tx_out.send(s);
        });
        let (tx_err, rx_err) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            let mut s = String::new();
            if let Some(p) = err_pipe.as_mut() { let _ = p.read_to_string(&mut s); }
            let _ = tx_err.send(s);
        });
        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Some(st),
                Ok(None) => {
                    if self.stop.load(Ordering::SeqCst) || Instant::now() > deadline {
                        kill_process_tree(child.id());
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => return Err(e.to_string()),
            }
        };
        *self.child_pid.lock().unwrap() = None;
        let out = rx_out.recv_timeout(Duration::from_secs(2)).unwrap_or_default();
        let err = rx_err.recv_timeout(Duration::from_secs(2)).unwrap_or_default();
        if self.stop.load(Ordering::SeqCst) { return Err("Dibatalkan pengguna.".into()); }
        match status {
            None => Err(format!("Timeout {} detik menjalankan {}.", timeout_secs, program.display())),
            Some(st) if st.success() => Ok(out),
            Some(st) => Err(format!("{} exit_code={}: {}", program.display(),
                st.code().unwrap_or(-1),
                if err.trim().is_empty() { out.trim().to_string() } else { err.trim().to_string() })),
        }
    }

    fn tool_read_file(&self, path: &str, max_chars: usize) -> Result<String, String> {
        let p = self.resolve(path)?;
        if !p.is_file() { return Ok(format!("File tidak ada: {}", path)); }
        let data = std::fs::read(&p).map_err(|e| e.to_string())?;
        if data.iter().take(4096).any(|b| *b == 0) {
            return Ok(format!("File biner, tidak ditampilkan: {} ({} byte)", path, data.len()));
        }
        Ok(clip_head_tail(&String::from_utf8_lossy(&data), max_chars.clamp(500, 20_000)))
    }

    fn tool_write_file(&self, path: &str, content: &str) -> Result<String, String> {
        let p = self.resolve(path)?;
        if let Some(parent) = p.parent() { std::fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
        std::fs::write(&p, content).map_err(|e| e.to_string())?;
        let rel = p.strip_prefix(&self.workspace).unwrap_or(&p).display();
        Ok(format!("Ditulis: {} ({} byte)", rel, content.len()))
    }

    fn tool_list_dir(&self, path: &str) -> Result<String, String> {
        let p = self.resolve(path)?;
        if !p.is_dir() { return Ok(format!("Folder tidak ada: {}", path)); }
        let mut entries: Vec<_> = std::fs::read_dir(&p).map_err(|e| e.to_string())?
            .filter_map(|e| e.ok()).collect();
        entries.sort_by_key(|e| (e.path().is_file(), e.file_name().to_string_lossy().to_lowercase()));
        let mut lines = vec![];
        for e in entries {
            let ep = e.path();
            let rel = ep.strip_prefix(&self.workspace).unwrap_or(&ep).display().to_string();
            if ep.is_dir() {
                lines.push(format!("{}/", rel));
            } else {
                let size = e.metadata().map(|m| m.len()).unwrap_or(0);
                lines.push(format!("{}  ({} byte)", rel, size));
            }
        }
        Ok(if lines.is_empty() { "(kosong)".into() } else { lines.join("\n") })
    }

    fn tool_search_files(&self, query: &str, path: &str) -> Result<String, String> {
        let root = self.resolve(path)?;
        let q = query.to_lowercase();
        let skip: HashSet<&str> = SKIP_DIRS.iter().cloned().collect();
        let mut hits = vec![];
        let mut stack = vec![root];
        while let Some(dir) = stack.pop() {
            if self.stop.load(Ordering::SeqCst) { return Ok("Dibatalkan pengguna.".into()); }
            let rd = match std::fs::read_dir(&dir) { Ok(r) => r, Err(_) => continue };
            for entry in rd.filter_map(|e| e.ok()) {
                let p = entry.path();
                if p.is_dir() {
                    if !skip.contains(entry.file_name().to_string_lossy().as_ref()) {
                        stack.push(p);
                    }
                } else if p.is_file() {
                    if entry.metadata().map(|m| m.len()).unwrap_or(0) > 2_000_000 { continue; }
                    if let Ok(text) = std::fs::read_to_string(&p) {
                        for (i, line) in text.lines().enumerate() {
                            if line.to_lowercase().contains(&q) {
                                let rel = p.strip_prefix(&self.workspace).unwrap_or(&p).display();
                                hits.push(format!("{}:{}: {}", rel, i + 1, line.trim().chars().take(200).collect::<String>()));
                                if hits.len() >= 100 {
                                    return Ok(format!("{}\n... [dibatasi 100 hasil]", hits.join("\n")));
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(if hits.is_empty() { "Tidak ditemukan.".into() } else { hits.join("\n") })
    }
}


// ------------------------------------------------------------------ ADB / logcat
pub const ADB_NOT_FOUND: &str = "adb tidak ketemu bolo. Install Android SDK Platform-Tools, lalu pastikan adb.exe ada di PATH atau di %LOCALAPPDATA%\\Android\\Sdk\\platform-tools, atau set environment ADB_PATH ke lokasi adb.exe.";

/// Cari adb: ADB_PATH -> ANDROID_HOME/ANDROID_SDK_ROOT -> PATH -> lokasi SDK umum.
pub fn find_adb() -> Option<PathBuf> {
    let exe = if cfg!(windows) { "adb.exe" } else { "adb" };
    if let Ok(p) = std::env::var("ADB_PATH") {
        let p = PathBuf::from(p.trim());
        if p.is_file() { return Some(p); }
    }
    for var in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Ok(root) = std::env::var(var) {
            let p = PathBuf::from(root).join("platform-tools").join(exe);
            if p.is_file() { return Some(p); }
        }
    }
    if let Ok(path) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path) {
            let p = dir.join(exe);
            if p.is_file() { return Some(p); }
        }
    }
    let mut candidates: Vec<PathBuf> = vec![];
    if cfg!(windows) {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            candidates.push(PathBuf::from(&local).join("Android").join("Sdk").join("platform-tools").join(exe));
        }
        if let Ok(home) = std::env::var("USERPROFILE") {
            candidates.push(PathBuf::from(&home).join("AppData").join("Local").join("Android").join("Sdk").join("platform-tools").join(exe));
            candidates.push(PathBuf::from(&home).join("Android").join("Sdk").join("platform-tools").join(exe));
        }
        candidates.push(PathBuf::from(r"C:\Android\platform-tools").join(exe));
        candidates.push(PathBuf::from(r"C:\platform-tools").join(exe));
    } else if let Ok(home) = std::env::var("HOME") {
        candidates.push(PathBuf::from(&home).join("Android").join("Sdk").join("platform-tools").join(exe));
        candidates.push(PathBuf::from(&home).join("Library").join("Android").join("sdk").join("platform-tools").join(exe));
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// Parse output `adb devices -l` -> [{serial, state, model}].
pub fn parse_adb_devices(out: &str) -> Vec<Value> {
    let mut devices = vec![];
    for line in out.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with("List of devices") || line.starts_with('*') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let serial = match parts.next() { Some(s) => s.to_string(), None => continue };
        let state = parts.next().unwrap_or("").to_string();
        if state.is_empty() { continue; }
        let mut model = String::new();
        for part in parts {
            if let Some(m) = part.strip_prefix("model:") { model = m.replace('_', " "); }
        }
        devices.push(json!({"serial": serial, "state": state, "model": model}));
    }
    devices
}

/// Token aman untuk argumen adb (package/tag/serial): huruf, angka, . _ - :
pub fn validate_adb_token(v: &str, what: &str) -> Result<(), String> {
    if v.is_empty() { return Ok(()); }
    if v.chars().all(|c| c.is_ascii_alphanumeric() || "._-:".contains(c)) {
        Ok(())
    } else {
        Err(format!("{} tidak valid: {}", what, v))
    }
}

pub fn validate_logcat_level(level: &str) -> Result<String, String> {
    let l = level.trim().to_uppercase();
    if l.is_empty() || ["V", "D", "I", "W", "E", "F"].contains(&l.as_str()) {
        Ok(l)
    } else {
        Err(format!("Level logcat tidak valid: {} (pakai V/D/I/W/E/F)", level))
    }
}

/// Susun argumen logcat. snapshot=true -> -d (dump lalu keluar) + -T lines;
/// snapshot=false -> stream live (panel UI). tag+level -> "tag:level *:S";
/// level saja -> "*:level". pid -> --pid=<pid> (filter package).
pub fn build_logcat_args(serial: &str, lines: Option<usize>, snapshot: bool,
                         tag: &str, level: &str, pid: Option<&str>) -> Result<Vec<String>, String> {
    validate_adb_token(serial, "serial")?;
    validate_adb_token(tag, "tag")?;
    let level = validate_logcat_level(level)?;
    let mut args: Vec<String> = vec![];
    if !serial.trim().is_empty() {
        args.push("-s".into());
        args.push(serial.trim().into());
    }
    args.push("logcat".into());
    args.push("-v".into());
    args.push("threadtime".into());
    if snapshot {
        args.push("-d".into());
        if let Some(n) = lines {
            args.push("-T".into());
            args.push(n.clamp(1, 5000).to_string());
        }
    }
    if let Some(pid) = pid {
        if !pid.trim().is_empty() {
            args.push(format!("--pid={}", pid.trim()));
        }
    }
    if !tag.trim().is_empty() {
        args.push(format!("{}:{}", tag.trim(), if level.is_empty() { "V" } else { &level }));
        args.push("*:S".into());
    } else if !level.is_empty() && level != "V" {
        args.push(format!("*:{}", level));
    }
    Ok(args)
}

/// Filter teks bebas (case-insensitive) untuk baris logcat.
pub fn logcat_line_matches(line: &str, search: &str) -> bool {
    let q = search.trim().to_lowercase();
    q.is_empty() || line.to_lowercase().contains(&q)
}

/// PID proses package di device (adb shell pidof), None bila tidak jalan.
pub fn adb_package_pid(adb: &Path, serial: &str, package: &str) -> Option<String> {
    let mut cmd = Command::new(adb);
    if !serial.trim().is_empty() { cmd.args(["-s", serial.trim()]); }
    cmd.args(["shell", "pidof", package]);
    hide_child_window(&mut cmd);
    let out = cmd.stdin(Stdio::null()).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.split_whitespace().next()
        .filter(|p| p.chars().all(|c| c.is_ascii_digit()))
        .map(|p| p.to_string())
}

/// Jalankan adb singkat (devices/clear) dan kembalikan stdout.
pub fn adb_capture(adb: &Path, args: &[String], timeout_secs: u64) -> Result<String, String> {
    let mut cmd = Command::new(adb);
    cmd.args(args);
    hide_child_window(&mut cmd);
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().map_err(|e| format!("Gagal menjalankan adb: {}", e))?;
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() > deadline {
                    kill_process_tree(child.id());
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("adb timeout {} detik.", timeout_secs));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    if out.status.success() {
        Ok(stdout)
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() { stdout.trim().to_string() } else { err })
    }
}

/// Bunuh proses + pohonnya (taskkill /T di Windows, grup proses di Unix).
pub fn kill_process_tree(pid: u32) {
    if cfg!(windows) {
        let mut c = Command::new("taskkill");
        c.args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        hide_child_window(&mut c);
        let _ = c.status();
    } else {
        // negatif = seluruh grup proses (pohon perintah), fallback pid saja
        let grp = Command::new("kill").args(["-9", "--", &format!("-{}", pid)])
            .stdout(Stdio::null()).stderr(Stdio::null()).status();
        if !matches!(grp, Ok(st) if st.success()) {
            let _ = Command::new("kill").args(["-9", &pid.to_string()])
                .stdout(Stdio::null()).stderr(Stdio::null()).status();
        }
    }
}

// ------------------------------------------------------------------ Compact
/// Estimasi token kasar (~4 karakter/token + overhead per pesan). Dipakai
/// untuk memicu auto-compact sebelum konteks meledak; bukan hitungan billing.
pub fn estimate_tokens_text(text: &str) -> u64 {
    (text.chars().count() as u64).div_ceil(4)
}

pub fn estimate_tokens_messages(messages: &[Value]) -> u64 {
    messages.iter().map(|m| {
        let mut n = 8u64;
        if let Some(c) = m["content"].as_str() { n += estimate_tokens_text(c); }
        if !m["tool_calls"].is_null() {
            n += estimate_tokens_text(&m["tool_calls"].to_string());
        }
        n
    }).sum()
}

fn compact_transcript(messages: &[Value]) -> String {
    let mut out = String::new();
    for m in messages {
        let role = m["role"].as_str().unwrap_or("?");
        let content = m["content"].as_str().unwrap_or("");
        out.push_str(&format!("\n[{}] {}\n", role, clip(content, 6000)));
        if let Some(calls) = m["tool_calls"].as_array() {
            for c in calls {
                out.push_str(&format!("[tool_call {}] {}\n",
                    c["function"]["name"].as_str().unwrap_or(""),
                    clip(c["function"]["arguments"].as_str().unwrap_or(""), 2000)));
            }
        }
    }
    out
}

fn summarize_chunk(settings: &Settings, transcript: &str, stop: &Arc<AtomicBool>) -> Result<String, String> {
    let messages = vec![
        json!({"role":"system","content":"Kamu adalah peringkas konteks untuk AI agent. Buat ringkasan padat tapi lengkap dalam Bahasa Indonesia dari transkrip percakapan berikut. WAJIB pertahankan: tujuan & keputusan pengguna, fakta penting, nama file/path/versi/hash, perubahan yang sudah dibuat, hasil tes/error persisnya, hal yang masih pending, dan preferensi pengguna. Buang basa-basi dan output tool yang panjang (cukup kesimpulannya). Jangan mengarang. Format: poin-poin berkelompok."}),
        json!({"role":"user","content":format!("Transkrip yang harus diringkas:\n{}", transcript)}),
    ];
    let resp = api_chat_cancellable(settings, &messages, false, stop)?;
    let text = resp["choices"][0]["message"]["content"].as_str().unwrap_or("").trim().to_string();
    if text.is_empty() { return Err("Model mengembalikan ringkasan kosong.".into()); }
    Ok(text)
}

/// Ringkas pesan lama jadi satu pesan ringkasan, sisakan ekor percakapan
/// terbaru (minimal 8 pesan / ~120K token). Mengembalikan info compact,
/// atau None bila belum perlu / tidak ada yang bisa diringkas.
/// force=true untuk /compact manual (abaikan threshold).
pub fn compact_api_messages(settings: &Settings, api_messages: &mut Vec<Value>,
                            force: bool) -> Result<Option<Value>, String> {
    compact_api_messages_cancellable(settings, api_messages, force,
                                     &Arc::new(AtomicBool::new(false)))
}

pub fn compact_api_messages_cancellable(settings: &Settings, api_messages: &mut Vec<Value>,
                            force: bool, stop: &Arc<AtomicBool>) -> Result<Option<Value>, String> {
    let threshold = if settings.compact_threshold_tokens == 0 {
        DEFAULT_COMPACT_THRESHOLD_TOKENS
    } else { settings.compact_threshold_tokens };
    let before = estimate_tokens_messages(api_messages);
    if !force && before < threshold { return Ok(None); }
    if api_messages.len() <= 8 { return Ok(None); }

    // tentukan ekor yang dipertahankan utuh
    let keep_tokens = (threshold / 6).clamp(500, 120_000);
    let mut tail_start = api_messages.len();
    let mut acc = 0u64;
    while tail_start > 0 {
        let kept = api_messages.len() - tail_start;
        if kept >= 8 && acc >= keep_tokens { break; }
        tail_start -= 1;
        acc += estimate_tokens_messages(&api_messages[tail_start..tail_start + 1]);
    }
    // jangan mulai ekor dari hasil tool yatim (tool_calls-nya ikut teringkas)
    while tail_start > 0 && api_messages[tail_start]["role"].as_str() == Some("tool") {
        tail_start -= 1;
    }
    if tail_start == 0 { return Ok(None); }

    let older: Vec<Value> = api_messages[..tail_start].to_vec();
    let tail: Vec<Value> = api_messages[tail_start..].to_vec();

    // ringkas per potongan ~175K token supaya request ringkasan tidak ikut meledak
    let transcript = compact_transcript(&older);
    let mut summaries = vec![];
    let mut rest = transcript.as_str();
    loop {
        if rest.chars().count() <= 700_000 {
            summaries.push(summarize_chunk(settings, rest, stop)?);
            break;
        }
        let cut = rest.char_indices().nth(700_000).map(|(i, _)| i).unwrap_or(rest.len());
        let (chunk, tail_str) = rest.split_at(cut);
        summaries.push(summarize_chunk(settings, chunk, stop)?);
        rest = tail_str;
    }
    let summary = if summaries.len() == 1 {
        summaries.remove(0)
    } else {
        summarize_chunk(settings, &summaries.join("\n\n--- ringkasan bagian ---\n\n"), stop)?
    };

    let mut compacted = vec![json!({
        "role": "user",
        "content": format!("[Ringkasan konteks hasil compact — {} pesan lama diringkas otomatis. \
            Anggap ini riwayat percakapan sebelumnya dan lanjutkan dari sini.]\n\n{}",
            older.len(), summary),
    })];
    compacted.extend(tail);
    let after = estimate_tokens_messages(&compacted);
    *api_messages = compacted;
    Ok(Some(json!({
        "type": "compact",
        "removed": older.len(),
        "before_tokens": before,
        "after_tokens": after,
        "threshold": threshold,
        "text": format!("🧹 Konteks di-compact: {} pesan lama diringkas (estimasi {}K → {}K token).",
            older.len(), before / 1000, after / 1000),
    })))
}

// ------------------------------------------------------------------ API + loop
/// Parse body respons chat apa pun bentuknya jadi bentuk OpenAI
/// {choices:[{message:{content,tool_calls}}],usage:{...}}:
/// - JSON OpenAI biasa
/// - SSE streaming `data: {...}` (provider anthropic-compatible via provider
///   kadang tetap streaming walau stream:false) — delta content/tool_calls
///   digabung, usage terakhir dipakai
/// - JSON Anthropic {content:[{type:"text",text:...}]} dinormalkan
/// - selain itu: error berisi potongan body asli, bukan error parse JSON
/// Akumulator delta SSE (OpenAI + Anthropic) -> bentuk OpenAI utuh.
#[derive(Default)]
struct ChatAccum {
    content: String,
    tool_calls: Vec<Value>,
    usage: Value,
    saw_data: bool,
}
impl ChatAccum {
    /// Terapkan satu event JSON SSE; kembalikan potongan teks baru (delta).
    fn apply(&mut self, v: &Value) -> Result<Option<String>, String> {
        self.saw_data = true;
        if v["usage"].is_object() { self.usage = v["usage"].clone(); }
        let mut delta_text = String::new();
        let delta = &v["choices"][0]["delta"];
        if let Some(t) = delta["content"].as_str() { delta_text.push_str(t); }
        if let Some(t) = v["choices"][0]["message"]["content"].as_str() {
            if self.content.is_empty() && delta_text.is_empty() { delta_text.push_str(t); }
        }
        // tool_calls utuh di message (bukan delta) pada event SSE
        let msg_calls = v["choices"][0]["message"]["tool_calls"].as_array().cloned();
        let delta_calls = delta["tool_calls"].as_array().cloned();
        for c in msg_calls.into_iter().flatten().chain(delta_calls.into_iter().flatten()) {
            let name_in = c["function"]["name"].as_str().unwrap_or("").to_string();
            let id_in = c["id"].as_str().unwrap_or("").to_string();
            // Index hilang (provider anthropic-compatible): chunk
            // lanjutan TANPA nama adalah kelanjutan call terakhir, BUKAN
            // call baru. Dulu unwrap_or(len) membuat entri baru ber-nama
            // kosong -> riwayat korup -> HTTP 400 function.name missing.
            let idx = match c["index"].as_u64() {
                Some(i) => i as usize,
                None => {
                    if !id_in.is_empty() {
                        if let Some(pos) = self.tool_calls.iter()
                            .position(|t| t["id"].as_str() == Some(id_in.as_str())) {
                            pos
                        } else if name_in.is_empty() && !self.tool_calls.is_empty() {
                            self.tool_calls.len() - 1
                        } else { self.tool_calls.len() }
                    } else if name_in.is_empty() {
                        self.tool_calls.len().saturating_sub(1)
                    } else if let Some(last) = self.tool_calls.last() {
                        let last_name = last["function"]["name"].as_str().unwrap_or("");
                        // nama utuh baru = call baru; nama sama = chunk ulang
                        if last_name.is_empty() || last_name == name_in {
                            self.tool_calls.len() - 1
                        } else { self.tool_calls.len() }
                    } else { 0 }
                }
            };
            while self.tool_calls.len() <= idx {
                self.tool_calls.push(json!({"id":"","type":"function",
                    "function":{"name":"","arguments":""}}));
            }
            if !id_in.is_empty() { self.tool_calls[idx]["id"] = json!(id_in); }
            if !name_in.is_empty() {
                let cur = self.tool_calls[idx]["function"]["name"].as_str().unwrap_or("").to_string();
                // fragment ("read_"+"file") ditempel; nama utuh yang
                // diulang provider tidak didobelkan.
                let merged = if cur.is_empty() || name_in == cur {
                    name_in.clone()
                } else if name_in.starts_with(&cur) {
                    name_in.clone()
                } else if cur.starts_with(&name_in) {
                    cur.clone()
                } else {
                    format!("{}{}", cur, name_in)
                };
                self.tool_calls[idx]["function"]["name"] = json!(merged);
            }
            let args_in = match &c["function"]["arguments"] {
                Value::String(s) => Some(s.clone()),
                Value::Null => None,
                other => Some(other.to_string()),
            };
            if let Some(a) = args_in {
                if !a.is_empty() {
                    let cur = self.tool_calls[idx]["function"]["arguments"].as_str().unwrap_or("").to_string();
                    let merged = if cur.is_empty() || a == cur {
                        a.clone()
                    } else if a.starts_with(&cur) && serde_json::from_str::<Value>(&a).is_ok() {
                        a.clone()
                    } else {
                        format!("{}{}", cur, a)
                    };
                    self.tool_calls[idx]["function"]["arguments"] = json!(merged);
                }
            }
        }
        // Anthropic SSE: content_block_start tool_use + input_json_delta
        if v["type"].as_str() == Some("content_block_start")
            && v["content_block"]["type"].as_str() == Some("tool_use") {
            let id = v["content_block"]["id"].as_str().unwrap_or("").to_string();
            let name = v["content_block"]["name"].as_str().unwrap_or("").to_string();
            if !name.is_empty()
                && !self.tool_calls.iter().any(|t| !id.is_empty() && t["id"].as_str() == Some(id.as_str())) {
                self.tool_calls.push(json!({"id": id, "type": "function",
                    "function": {"name": name, "arguments": ""}}));
            }
        }
        if v["type"].as_str() == Some("content_block_delta") {
            if let Some(p) = v["delta"]["partial_json"].as_str() {
                if let Some(last) = self.tool_calls.last_mut() {
                    let cur = last["function"]["arguments"].as_str().unwrap_or("").to_string();
                    last["function"]["arguments"] = json!(format!("{}{}", cur, p));
                }
            }
        }
        if let Some(t) = v["delta"]["text"].as_str() { delta_text.push_str(t); }
        if v["type"].as_str() == Some("error") {
            let msg = v["error"]["message"].as_str().unwrap_or("error tidak dikenal");
            return Err(format!("Provider error: {}", msg.chars().take(1000).collect::<String>()));
        }
        self.content.push_str(&delta_text);
        Ok(if delta_text.is_empty() { None } else { Some(delta_text) })
    }
    fn finish(self) -> Value {
        let mut msg = json!({"role":"assistant","content":self.content});
        // jangan pernah simpan tool_call ber-nama kosong ke riwayat
        let calls: Vec<Value> = self.tool_calls.into_iter().enumerate()
            .filter(|(_, c)| !c["function"]["name"].as_str().unwrap_or("").trim().is_empty())
            .map(|(i, mut c)| {
                if c["id"].as_str().unwrap_or("").is_empty() {
                    c["id"] = json!(format!("call_{}", i));
                }
                c["type"] = json!("function");
                if c["function"]["arguments"].as_str().unwrap_or("").trim().is_empty() {
                    c["function"]["arguments"] = json!("{}");
                }
                if let Some(obj) = c.as_object_mut() { obj.remove("index"); }
                c
            }).collect();
        if !calls.is_empty() { msg["tool_calls"] = json!(calls); }
        json!({"choices":[{"message":msg}],"usage":self.usage})
    }
}

pub fn parse_chat_body(body: &str) -> Result<Value, String> {
    let trimmed = body.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        return Ok(normalize_chat_json(v));
    }
    let mut acc = ChatAccum::default();
    for line in body.lines() {
        let line = line.trim();
        let Some(data) = line.strip_prefix("data:") else { continue };
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" { continue; }
        let Ok(v) = serde_json::from_str::<Value>(data) else { continue };
        acc.apply(&v)?;
    }
    if acc.saw_data { return Ok(acc.finish()); }
    if let (Some(st), Some(e)) = (trimmed.find('{'), trimmed.rfind('}')) {
        if let Ok(v) = serde_json::from_str::<Value>(&trimmed[st..=e]) {
            return Ok(normalize_chat_json(v));
        }
    }
    let excerpt: String = trimmed.chars().take(1000).collect();
    if excerpt.is_empty() {
        Err("Respons kosong dari provider (body 0 byte). Coba lagi / cek model di provider kamu.".into())
    } else {
        Err(format!("Respons provider bukan JSON: {}", excerpt))
    }
}

fn normalize_chat_json(mut v: Value) -> Value {
    if v["choices"].is_array() {
        // saring tool_call ber-nama kosong + buang field index sisa delta
        if let Some(calls) = v["choices"][0]["message"]["tool_calls"].as_array().cloned() {
            let kept: Vec<Value> = calls.into_iter().enumerate()
                .filter(|(_, c)| !c["function"]["name"].as_str().unwrap_or("").trim().is_empty())
                .map(|(i, mut c)| {
                    if c["id"].as_str().unwrap_or("").is_empty() {
                        c["id"] = json!(format!("call_{}", i));
                    }
                    c["type"] = json!("function");
                    match &c["function"]["arguments"] {
                        Value::String(s) if !s.trim().is_empty() => {}
                        Value::String(_) | Value::Null => {
                            c["function"]["arguments"] = json!("{}");
                        }
                        other => {
                            let s = other.to_string();
                            c["function"]["arguments"] = json!(s);
                        }
                    }
                    if let Some(obj) = c.as_object_mut() { obj.remove("index"); }
                    c
                }).collect();
            if kept.is_empty() {
                if let Some(obj) = v["choices"][0]["message"].as_object_mut() {
                    obj.remove("tool_calls");
                }
            } else {
                v["choices"][0]["message"]["tool_calls"] = json!(kept);
            }
        }
        return v;
    }
    // Anthropic: {content:[{type:"text",text:"..."}],usage:{input_tokens,output_tokens}}
    if let Some(blocks) = v["content"].as_array() {
        let text: String = blocks.iter()
            .filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("");
        let usage = json!({
            "prompt_tokens": v["usage"]["input_tokens"].as_u64().unwrap_or(0),
            "completion_tokens": v["usage"]["output_tokens"].as_u64().unwrap_or(0),
        });
        let mut msg = json!({"role":"assistant","content":text});
        let calls: Vec<Value> = blocks.iter().enumerate()
            .filter(|(_, b)| b["type"].as_str() == Some("tool_use")
                && !b["name"].as_str().unwrap_or("").trim().is_empty())
            .map(|(i, b)| json!({
                "id": b["id"].as_str().filter(|s| !s.is_empty())
                    .map(|s| s.to_string()).unwrap_or_else(|| format!("call_{}", i)),
                "type": "function",
                "function": {"name": b["name"].as_str().unwrap_or(""),
                    "arguments": if b["input"].is_null() { "{}".to_string() }
                        else { b["input"].to_string() }},
            })).collect();
        if !calls.is_empty() { msg["tool_calls"] = json!(calls); }
        return json!({"choices":[{"message":msg}],"usage":usage});
    }
    if let Some(msg) = v["error"]["message"].as_str() {
        return json!({"choices":[{"message":{"role":"assistant",
            "content":format!("Provider error: {}", msg)}}],"usage":{}});
    }
    v
}

pub fn api_chat(settings: &Settings, messages: &[Value], with_tools: bool) -> Result<Value, String> {
    api_chat_cancellable(settings, messages, with_tools, &Arc::new(AtomicBool::new(false)))
}

/// Seperti api_chat, tapi Stop langsung memutus tunggu respons provider
/// (Err(CANCELLED) dalam ~50ms, bukan menunggu timeout 300 detik).
pub fn api_chat_cancellable(settings: &Settings, messages: &[Value], with_tools: bool,
                            stop: &Arc<AtomicBool>) -> Result<Value, String> {
    let settings = settings.clone();
    let messages: Vec<Value> = messages.to_vec();
    run_cancellable(stop, move || api_chat_blocking(&settings, &messages, with_tools))
}

/// Agent HTTP bersama: koneksi keep-alive dipakai ulang antar-request
/// (tidak handshake TCP/TLS baru tiap langkah agent). ureq Agent clone
/// berbagi pool koneksi yang sama.
fn shared_agent() -> ureq::Agent {
    use std::sync::OnceLock;
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(20))
        .timeout_read(Duration::from_secs(300))
        .timeout_write(Duration::from_secs(60))
        .max_idle_connections(8)
        .max_idle_connections_per_host(4)
        .build()).clone()
}

/// Provider anthropic-compatible (ARX/Claude via provider) mendukung
/// prompt caching: prefix stabil (system + tools + riwayat lama) tidak
/// diproses ulang tiap request, jadi konteks besar tetap cepat ala
/// Antigravity. Provider lain tidak dikirimi cache_control.
fn supports_prompt_cache(provider: &Provider) -> bool {
    let hay = format!("{} {} {}", provider.name, provider.base_url, provider.model)
        .to_lowercase();
    ["anthropic", "claude", "arx", "tes1"].iter().any(|k| hay.contains(k))
}

/// Bangun payload dengan struktur cache-friendly: system+tools stabil di
/// depan (tidak pernah berubah antar-langkah), breakpoint cache_control
/// di system, tool terakhir, dan pesan sebelum terakhir (prefix riwayat
/// yang sudah final). Pesan terakhir selalu baru, tidak di-cache.
pub fn build_chat_payload(settings: &Settings, messages: &[Value],
                          with_tools: bool, stream: bool, cache: bool) -> Value {
    let provider = settings.active();
    let mut msgs: Vec<Value> = messages.to_vec();
    if cache && !msgs.is_empty() {
        msgs[0]["cache_control"] = json!({"type": "ephemeral"});
        if msgs.len() > 2 {
            let idx = msgs.len() - 2;
            msgs[idx]["cache_control"] = json!({"type": "ephemeral"});
        }
    }
    let mut payload = json!({
        "model": provider.model,
        "messages": msgs,
        "temperature": settings.temperature,
        "stream": stream,
    });
    if stream {
        payload["stream_options"] = json!({"include_usage": true});
    }
    if with_tools {
        let mut tools = tool_defs();
        if cache {
            if let Some(last) = tools.as_array_mut().and_then(|a| a.last_mut()) {
                last["cache_control"] = json!({"type": "ephemeral"});
            }
        }
        payload["tools"] = tools;
        payload["tool_choice"] = json!("auto");
    }
    payload
}

fn api_chat_blocking(settings: &Settings, messages: &[Value], with_tools: bool) -> Result<Value, String> {
    let provider = settings.active();
    let url = format!("{}/chat/completions", provider.base_url.trim_end_matches('/'));
    let agent = shared_agent();
    let mut cache = supports_prompt_cache(&provider);
    loop {
        let payload = build_chat_payload(settings, messages, with_tools, false, cache);
        match agent.post(&url)
            .set("Content-Type", "application/json")
            .set("Authorization", &format!("Bearer {}", provider.api_key))
            .send_json(payload)
        {
            Ok(resp) => {
                let body = resp.into_string().map_err(|e| format!("Gagal baca respons: {}", e))?;
                return parse_chat_body(&body);
            }
            Err(ureq::Error::Status(code, resp)) => {
                let body = resp.into_string().unwrap_or_default();
                // provider menolak cache_control -> coba lagi tanpa cache
                if cache && body.to_lowercase().contains("cache") {
                    cache = false;
                    continue;
                }
                return Err(format!("HTTP {}: {}", code, body.chars().take(2000).collect::<String>()));
            }
            Err(e) => return Err(format!("Tidak bisa konek ke {}: {}", url, e)),
        }
    }
}

/// Batas diam provider: tidak ada data sama sekali selama ini -> timeout
/// jelas + saran retry, bukan "Berpikir..." tanpa akhir.
pub const PROVIDER_IDLE_TIMEOUT_SECS: u64 = 90;

enum StreamMsg {
    Delta(String),
    Done(Result<Value, String>),
}

/// Chat streaming: kirim stream:true, delta teks diteruskan ke UI token
/// demi token lewat event {"type":"delta"}. Status menunggu/menerima
/// dikirim sebagai event status. Stop tetap instan (~100ms). Provider
/// yang tidak mendukung stream / membalas JSON biasa tetap ditangani.
/// Error sementara (timeout/502/503/504/koneksi) sebelum ada delta
/// dicoba ulang sekali otomatis.
pub fn api_chat_streaming(settings: &Settings, messages: &[Value], with_tools: bool,
                          stop: &Arc<AtomicBool>, on_event: &dyn Fn(Value)) -> Result<Value, String> {
    api_chat_streaming_timeout(settings, messages, with_tools, stop, on_event,
                               Duration::from_secs(PROVIDER_IDLE_TIMEOUT_SECS))
}

pub fn api_chat_streaming_timeout(settings: &Settings, messages: &[Value], with_tools: bool,
                                  stop: &Arc<AtomicBool>, on_event: &dyn Fn(Value),
                                  idle_timeout: Duration) -> Result<Value, String> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        on_event(json!({"type":"status","text": if attempt == 1 {
            "⏳ Menunggu provider...".to_string()
        } else {
            "↻ Provider lambat/error, mencoba lagi (2/2)...".to_string()
        }}));
        let (result, got_delta) = api_chat_stream_once(settings, messages, with_tools, stop, on_event, idle_timeout);
        match result {
            Ok(v) => return Ok(v),
            Err(e) if e == CANCELLED => return Err(e),
            Err(e) => {
                let low = e.to_lowercase();
                // provider menolak parameter stream -> fallback non-stream sekali
                if !got_delta && low.contains("stream") && attempt == 1 {
                    on_event(json!({"type":"status","text":"Provider tidak mendukung streaming, pakai mode biasa..."}));
                    let settings2 = settings.clone();
                    let messages2: Vec<Value> = messages.to_vec();
                    return run_cancellable(stop, move || api_chat_blocking(&settings2, &messages2, with_tools));
                }
                let retryable = !got_delta && (low.contains("timeout") || low.contains("tidak mengirim data")
                    || low.contains("http 502") || low.contains("http 503") || low.contains("http 504")
                    || low.contains("tidak bisa konek"));
                if retryable && attempt == 1 {
                    // jeda singkat, tetap bisa di-Stop
                    let until = Instant::now() + Duration::from_secs(2);
                    while Instant::now() < until {
                        if stop.load(Ordering::SeqCst) { return Err(CANCELLED.into()); }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    continue;
                }
                return Err(e);
            }
        }
    }
}

fn api_chat_stream_once(settings: &Settings, messages: &[Value], with_tools: bool,
                        stop: &Arc<AtomicBool>, on_event: &dyn Fn(Value),
                        idle_timeout: Duration) -> (Result<Value, String>, bool) {
    if stop.load(Ordering::SeqCst) { return (Err(CANCELLED.into()), false); }
    let settings = settings.clone();
    let messages: Vec<Value> = messages.to_vec();
    let (tx, rx) = std::sync::mpsc::channel::<StreamMsg>();
    std::thread::spawn(move || {
        let r = api_chat_stream_blocking(&settings, &messages, with_tools, &tx);
        let _ = tx.send(StreamMsg::Done(r));
    });
    let mut got_delta = false;
    let mut last_activity = Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(StreamMsg::Delta(t)) => {
                if !got_delta {
                    got_delta = true;
                    on_event(json!({"type":"status","text":"✍️ Menerima stream..."}));
                }
                last_activity = Instant::now();
                on_event(json!({"type":"delta","text":t}));
            }
            Ok(StreamMsg::Done(r)) => return (r, got_delta),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if stop.load(Ordering::SeqCst) { return (Err(CANCELLED.into()), got_delta); }
                if last_activity.elapsed() > idle_timeout {
                    return (Err(format!(
                        "⏱️ Timeout: provider tidak mengirim data selama {} detik.                          Provider/model sedang lambat atau macet — tekan ↻ Kirim ulang,                          atau ganti model/provider lalu coba lagi.",
                        idle_timeout.as_secs())), got_delta);
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return (Err("Thread request mati tak terduga.".into()), got_delta);
            }
        }
    }
}

fn api_chat_stream_blocking(settings: &Settings, messages: &[Value], with_tools: bool,
                            tx: &std::sync::mpsc::Sender<StreamMsg>) -> Result<Value, String> {
    let provider = settings.active();
    let url = format!("{}/chat/completions", provider.base_url.trim_end_matches('/'));
    let agent = shared_agent();
    let mut cache = supports_prompt_cache(&provider);
    let resp = loop {
        let payload = build_chat_payload(settings, messages, with_tools, true, cache);
        match agent.post(&url)
            .set("Content-Type", "application/json")
            .set("Authorization", &format!("Bearer {}", provider.api_key))
            .set("Accept", "text/event-stream")
            .send_json(payload)
        {
            Ok(r) => break r,
            Err(ureq::Error::Status(code, resp)) => {
                let body = resp.into_string().unwrap_or_default();
                if cache && body.to_lowercase().contains("cache") {
                    cache = false;
                    continue;
                }
                return Err(format!("HTTP {}: {}", code, body.chars().take(2000).collect::<String>()));
            }
            Err(e) => return Err(format!("Tidak bisa konek ke {}: {}", url, e)),
        }
    };
    let mut reader = BufReader::new(resp.into_reader());
    let mut acc = ChatAccum::default();
    let mut raw = String::new();
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => return Err(format!("Gagal baca stream: {}", e)),
        }
        let trimmed = line.trim();
        if let Some(data) = trimmed.strip_prefix("data:") {
            let data = data.trim();
            if data.is_empty() || data == "[DONE]" { continue; }
            if let Ok(v) = serde_json::from_str::<Value>(data) {
                if let Some(t) = acc.apply(&v)? {
                    let _ = tx.send(StreamMsg::Delta(t));
                }
            }
        } else if !trimmed.is_empty() {
            raw.push_str(&line);
        }
    }
    if acc.saw_data { return Ok(acc.finish()); }
    // provider membalas JSON biasa walau diminta stream
    let v = parse_chat_body(&raw)?;
    if let Some(t) = v["choices"][0]["message"]["content"].as_str() {
        if !t.is_empty() { let _ = tx.send(StreamMsg::Delta(t.to_string())); }
    }
    Ok(v)
}

pub fn parse_fallback_tool(content: &str) -> Option<(String, Value)> {
    let start = content.find("```tool")?;
    let rest = &content[start + 7..];
    let end = rest.find("```")?;
    let obj: Value = serde_json::from_str(rest[..end].trim()).ok()?;
    Some((obj["name"].as_str()?.to_string(), obj.get("arguments").cloned().unwrap_or(json!({}))))
}

const FALLBACK_INSTRUCTION: &str = "\n\nJika perlu memakai tool, balas HANYA dengan blok:\n\
```tool\n{\"name\": \"run_command\", \"arguments\": {\"command\": \"...\"}}\n```\n\
Tool tersedia: run_command(command), read_file(path), write_file(path, content), web_search(query), read_page(url), \
list_dir(path), search_files(query), adb_devices(), adb_logcat(package/tag/level/lines). Setelah hasil tool diberikan, lanjutkan.";

/// Events: {"type":"status"|"assistant"|"tool_start"|"tool_result", ...}
pub fn run_agent(settings: &Settings, api_messages: &mut Vec<Value>, executor: &ToolExecutor,
                 on_event: &dyn Fn(Value), stop: &Arc<AtomicBool>, skills_prompt: &str) -> Result<(), String> {
    let system = format!("{}{}\nWorkspace saat ini: {}", settings.system_prompt, skills_prompt, executor.workspace.display());
    // riwayat lama yang korup (tool_call nama kosong dsb) dibersihkan dulu
    // supaya Resume chat lama tidak error 400 function.name lagi.
    *api_messages = sanitize_history(api_messages);
    let mut use_tools = true;
    let mut sanitized_retry = false;
    let mut compact_failed = false;
    let mut last_prompt_tokens = 0u64;

    // TANPA batas langkah: jalan terus sampai tugas selesai / Stop ditekan.
    let mut _step: u32 = 0;
    loop {
        _step += 1;
        if stop.load(Ordering::SeqCst) {
            on_event(json!({"type":"status","text":"Dihentikan."}));
            return Ok(());
        }
        // auto-compact 750K: estimasi lokal atau usage nyata dari provider
        let threshold = if settings.compact_threshold_tokens == 0 {
            DEFAULT_COMPACT_THRESHOLD_TOKENS
        } else { settings.compact_threshold_tokens };
        let est = estimate_tokens_text(&system) + estimate_tokens_messages(api_messages);
        if !compact_failed && (est >= threshold || last_prompt_tokens >= threshold) {
            on_event(json!({"type":"status","text":format!(
                "🧹 Konteks ~{}K token, auto-compact dulu...", est.max(last_prompt_tokens) / 1000)}));
            match compact_api_messages_cancellable(settings, api_messages, true, stop) {
                Ok(Some(info)) => {
                    last_prompt_tokens = 0;
                    on_event(info);
                }
                Ok(None) => { compact_failed = true; }
                Err(e) if e == CANCELLED => {
                    on_event(json!({"type":"status","text":"Dihentikan."}));
                    return Ok(());
                }
                Err(e) => {
                    compact_failed = true;
                    on_event(json!({"type":"status","text":format!(
                        "Auto-compact gagal ({}), lanjut tanpa compact.", e)}));
                }
            }
            if stop.load(Ordering::SeqCst) { return Ok(()); }
        }
        on_event(json!({"type":"status","text":format!("⏳ Menunggu provider... (langkah {})", _step)}));
        let sys = if use_tools { system.clone() } else { format!("{}{}", system, FALLBACK_INSTRUCTION) };
        let mut messages = vec![json!({"role":"system","content":sys})];
        // payload ramping: hasil tool lama dipangkas, total dibatasi
        messages.extend(prune_history_for_request(api_messages));

        let resp = match api_chat_streaming(settings, &messages, use_tools, stop, on_event) {
            Ok(r) => r,
            Err(e) if e == CANCELLED => {
                on_event(json!({"type":"status","text":"Dihentikan."}));
                return Ok(());
            }
            Err(e) => {
                let low = e.to_lowercase();
                // riwayat tool_call ditolak provider: bersihkan + coba sekali
                // lagi DENGAN tools. Dulu error apa pun berbau "tool/function"
                // langsung fallback dan riwayat korup yang sama dikirim ulang
                // tanpa henti (400 function.name missing berulang).
                if !sanitized_retry && (low.contains("tool_calls")
                    || low.contains("function.name")
                    || low.contains("tool_call_id")) {
                    sanitized_retry = true;
                    *api_messages = sanitize_history(api_messages);
                    on_event(json!({"type":"status","text":"Riwayat tool dibersihkan, coba lagi..."}));
                    continue;
                }
                let unsupported = low.contains("does not support")
                    || low.contains("not support")
                    || low.contains("unsupported")
                    || low.contains("no endpoints found that support tool");
                if use_tools && unsupported
                    && (low.contains("tool") || low.contains("function")) {
                    use_tools = false;
                    on_event(json!({"type":"status","text":"Model tidak mendukung function calling, pakai mode fallback..."}));
                    continue;
                }
                return Err(e);
            }
        };
        if stop.load(Ordering::SeqCst) { return Ok(()); }
        if let Some(pt) = resp["usage"]["prompt_tokens"].as_u64() {
            last_prompt_tokens = pt;
        }

        let msg = resp["choices"][0]["message"].clone();
        let content = msg["content"].as_str().unwrap_or("").to_string();
        let tool_calls = msg["tool_calls"].as_array().cloned().unwrap_or_default();

        if !tool_calls.is_empty() {
            api_messages.push(json!({"role":"assistant","content":content,"tool_calls":tool_calls}));
            if !content.trim().is_empty() {
                on_event(json!({"type":"assistant","text":content}));
            }
            // tool baca-saja independen jalan paralel; tulis/perintah urut.
            // Di mode "ask" tetap urut supaya dialog approval tidak bertumpuk.
            let parsed: Vec<(String, Value)> = tool_calls.iter().map(|call| {
                (call["function"]["name"].as_str().unwrap_or("").to_string(),
                 serde_json::from_str(call["function"]["arguments"].as_str().unwrap_or("{}"))
                     .unwrap_or(json!({})))
            }).collect();
            let parallel = parsed.len() > 1
                && executor.approval_mode != "ask"
                && parsed.iter().all(|(name, _)| READ_TOOLS.contains(&name.as_str()))
                && !stop.load(Ordering::SeqCst);
            let results: Vec<String> = if parallel {
                for (name, args) in &parsed {
                    on_event(json!({"type":"tool_start","name":name,"args":args}));
                }
                std::thread::scope(|scope| {
                    let handles: Vec<_> = parsed.iter()
                        .map(|(name, args)| scope.spawn(move || executor.execute(name, args)))
                        .collect();
                    handles.into_iter()
                        .map(|h| h.join().unwrap_or_else(|_| "Error: thread tool mati.".into()))
                        .collect()
                })
            } else {
                parsed.iter().map(|(name, args)| {
                    if stop.load(Ordering::SeqCst) {
                        return "Dibatalkan pengguna (Stop).".to_string();
                    }
                    on_event(json!({"type":"tool_start","name":name,"args":args}));
                    executor.execute(name, args)
                }).collect()
            };
            for (call, ((name, args), result)) in
                tool_calls.iter().zip(parsed.iter().zip(results.iter()))
            {
                on_event(json!({"type":"tool_result","name":name,"args":args,"result":result}));
                api_messages.push(json!({
                    "role":"tool",
                    "tool_call_id": call["id"].as_str().unwrap_or(name.as_str()),
                    // ke model/riwayat: versi terbatas; UI sudah dapat penuh
                    "content": model_tool_result(result),
                }));
            }
            // checkpoint: simpan api_messages supaya tugas bisa di-Resume
            // sesudah Stop/error/app restart, tanpa mengulang dari awal
            on_event(json!({"type":"checkpoint","messages":api_messages.clone()}));
            if stop.load(Ordering::SeqCst) {
                on_event(json!({"type":"status","text":"Dihentikan."}));
                return Ok(());
            }
            continue;
        }

        if !use_tools {
            if let Some((name, args)) = parse_fallback_tool(&content) {
                api_messages.push(json!({"role":"assistant","content":content}));
                on_event(json!({"type":"tool_start","name":name,"args":args}));
                let result = executor.execute(&name, &args);
                on_event(json!({"type":"tool_result","name":name,"args":args,"result":result}));
                api_messages.push(json!({"role":"user","content":format!("Hasil tool {}:\n{}", name, model_tool_result(&result))}));
                on_event(json!({"type":"checkpoint","messages":api_messages.clone()}));
                continue;
            }
        }

        api_messages.push(json!({"role":"assistant","content":content}));
        on_event(json!({"type":"assistant","text": if content.is_empty() { "(jawaban kosong)".into() } else { content }}));
        return Ok(());
    }
    #[allow(unreachable_code)]
    Ok(())
}

/// Tes koneksi provider: GET {base_url}/models -> daftar model id.
pub fn list_models(base_url: &str, api_key: &str) -> Result<Vec<String>, String> {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(30)).build();
    let mut req = agent.get(&url);
    if !api_key.is_empty() {
        req = req.set("Authorization", &format!("Bearer {}", api_key));
    }
    match req.call() {
        Ok(resp) => {
            let body = resp.into_string().map_err(|e| format!("Gagal baca respons: {}", e))?;
            let v: Value = serde_json::from_str(body.trim()).map_err(|_| format!(
                "Respons /models bukan JSON: {}", body.trim().chars().take(500).collect::<String>()))?;
            let mut models: Vec<String> = v["data"].as_array()
                .map(|arr| arr.iter().filter_map(|m| m["id"].as_str().map(|s| s.to_string())).collect())
                .unwrap_or_default();
            models.sort();
            Ok(models)
        }
        Err(ureq::Error::Status(code, resp)) => {
            let body = resp.into_string().unwrap_or_default();
            Err(format!("HTTP {}: {}", code, body.chars().take(500).collect::<String>()))
        }
        Err(e) => Err(format!("Tidak bisa konek ke {}: {}", url, e)),
    }
}
