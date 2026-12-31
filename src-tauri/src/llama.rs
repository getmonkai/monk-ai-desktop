// Runs llama.cpp's llama-server as a child process, bound to 127.0.0.1 only. The phone never reaches it
// directly: it goes through the encrypted link in link.rs.
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const CONTEXT_TOKENS: u32 = 8192;
// Any size a person types (owner, 2026-12-31). Below 4k a card check no longer fits.
pub fn context_or_default(asked: Option<u32>) -> u32 {
    asked.map_or(CONTEXT_TOKENS, |n| n.clamp(4096, 1_048_576))
}

// The last lines llama-server wrote, for the reason when a model does not load.
type Said = Arc<Mutex<std::collections::VecDeque<String>>>;

// What went wrong, in plain words, from llama-server's own lines.
fn why(said: &[String]) -> String {
    let all = said.join("\n").to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| all.contains(w));
    if has(&["unknown model architecture", "unknown pre-tokenizer", "unsupported model"]) {
        return "Monk AI's engine does not know this kind of model yet.".into();
    }
    if has(&["failed to allocate", "unable to allocate", "out of memory", "outofdevicememory", "outofhostmemory", "bad allocation", "alloc_buffer"]) {
        return "This computer does not have enough free memory for this model. Close other apps, pick a smaller context window or a smaller model.".into();
    }
    if has(&["failed to read key-value", "invalid magic", "not within the file bounds", "corrupted", "failed to read tensor"]) {
        return "This model file is damaged or not complete. Download it again.".into();
    }
    // The engine's own words, without its clock and folders.
    let last = said.iter().rev().find(|l| l.contains(" E ") && !l.contains("exiting due to")).and_then(|l| l.split(" E ").nth(1)).map(|l| l.split(['\'', '\\', '/']).next().unwrap_or(l).trim().to_string());
    match last {
        Some(l) if !l.is_empty() => format!("This model could not be loaded. The engine said: {}", l.chars().take(160).collect::<String>()),
        _ => "This model could not be loaded. The file may be damaged or not supported.".into(),
    }
}

// A 12 GB file on a slow drive needs more than the two minutes a small one gets.
fn patience(bytes: u64) -> Duration {
    Duration::from_secs(120 + bytes / 1_000_000_000 * 30)
}

pub struct Server {
    child: Child,
    pub port: u16,
    // A fresh key each launch, so other programs and web pages on this PC cannot use the server on 127.0.0.1.
    pub api_key: String,
    // True when the model was started with its image projector, so it can read photos.
    pub can_see: bool,
    pub context: u32,
    pub model: std::path::PathBuf,
    // Layers on the graphics card, as asked for. None: the engine fits as many as there is room for.
    pub gpu_layers: Option<u32>,
    // What it really got: layers on the graphics card, of how many.
    placed: Arc<Mutex<Option<(u32, u32)>>>,
}

impl Server {
    pub fn pid(&self) -> u32 {
        self.child.id()
    }
    pub fn on_gpu(&self) -> Option<(u32, u32)> {
        self.placed.lock().ok().and_then(|p| *p)
    }
}

// "load_tensors: offloaded 20/37 layers to GPU"
fn placed_in(line: &str) -> Option<(u32, u32)> {
    let (on, all) = line.split_once("offloaded ")?.1.split_once(" layers to GPU")?.0.split_once('/')?;
    Some((on.parse().ok()?, all.parse().ok()?))
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn free_port() -> std::io::Result<u16> {
    Ok(std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

pub async fn start(binary: &Path, model: &Path, context: u32, gpu_layers: Option<u32>) -> Result<Server, String> {
    let _work = crate::updates::work();
    crate::updates::STOPPED.store(false, std::sync::atomic::Ordering::SeqCst);
    // An imported model's file may have moved since it was remembered.
    if !model.exists() {
        return Err("Model file not found.".into());
    }
    let port = free_port().map_err(|e| e.to_string())?;
    let api_key: String = {
        use rand::RngCore;
        let mut b = [0u8; 24];
        rand::rngs::OsRng.fill_bytes(&mut b);
        b.iter().map(|x| format!("{x:02x}")).collect()
    };
    let mut cmd = Command::new(binary);
    cmd.arg("-m").arg(model)
        .args(["-c", &context.to_string(), "--host", "127.0.0.1", "--port", &port.to_string()])
        // jinja: tool calling.
        .args(["--jinja", "--api-key", &api_key])
        // Memory for chats left earlier (its own limit is 8 GB, too much beside other apps). An older chat is read again.
        .args(["--cache-ram", "1024"])
        // Level 4 says how many layers went to the graphics card.
        .args(["-lv", "4"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    // Thoughts stay in the text as <think>, which the phone already splits. gpt-oss marks them its own way, so there the
    // engine takes them out and link.rs puts the tags on.
    let facts = crate::gguf::facts(model);
    cmd.args(["--reasoning-format", if facts["general.architecture"] == "gpt-oss" { "deepseek" } else { "none" }]);
    // Left out, the engine measures the free graphics memory and puts the rest in normal memory. A fixed 99 turned that
    // off, so a 12 GB gpt-oss could not start on an 8 GB card (owner, 2026-12-31).
    if let Some(n) = gpu_layers {
        cmd.args(["-ngl", &n.to_string()]);
    }
    // A vision model's image projector sits next to it as <name>.mmproj.gguf, downloaded with it.
    let mmproj = model.with_extension("mmproj.gguf");
    let can_see = mmproj.exists();
    if can_see {
        cmd.arg("--mmproj").arg(&mmproj);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = cmd.spawn().map_err(|e| format!("llama-server could not start: {e}"))?;
    let said = Said::default();
    let placed = Arc::new(Mutex::new(None));
    // Read to the end, or the engine would stop when the pipe is full.
    let reader = child.stderr.take().map(|e| {
        let (said, placed) = (said.clone(), placed.clone());
        std::thread::spawn(move || {
            let mut lines = std::io::BufReader::new(e);
            let mut raw = Vec::new();
            while lines.read_until(b'\n', &mut raw).is_ok_and(|n| n > 0) {
                if let (Some(n), Ok(mut p)) = (placed_in(&String::from_utf8_lossy(&raw)), placed.lock()) {
                    *p = Some(n);
                }
                if let Ok(mut s) = said.lock() {
                    if s.len() == 60 {
                        s.pop_front();
                    }
                    s.push_back(String::from_utf8_lossy(&raw).trim_end().to_string());
                }
                raw.clear();
            }
        })
    });
    let mut server = Server { child, port, api_key, can_see, context, model: model.to_path_buf(), gpu_layers, placed };
    let health = format!("http://127.0.0.1:{port}/health");
    let started = Instant::now();
    let client = reqwest::Client::new();
    let limit = patience(std::fs::metadata(model).map_or(0, |m| m.len()));
    while started.elapsed() < limit {
        // A file llama-server cannot read makes it exit: stop waiting then.
        if matches!(server.child.try_wait(), Ok(Some(_))) {
            // The reader ends with the engine, so every line is in.
            if let Some(r) = reader {
                let _ = r.join();
            }
            let lines: Vec<String> = said.lock().map(|s| s.iter().cloned().collect()).unwrap_or_default();
            return Err(why(&lines));
        }
        if let Ok(r) = client.get(&health).send().await {
            if r.status().is_success() {
                return Ok(server);
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    Err(format!("The model did not finish loading in {} minutes.", limit.as_secs() / 60))
}

pub fn binary_in(resource_dir: &Path) -> PathBuf {
    resource_dir.join("llama").join(if cfg!(windows) { "llama-server.exe" } else { "llama-server" })
}

#[cfg(test)]
mod context_tests {
    #[test]
    fn any_size_counts_within_reason() {
        assert_eq!(super::context_or_default(Some(12_000)), 12_000);
        assert_eq!(super::context_or_default(Some(100)), 4096);
        assert_eq!(super::context_or_default(Some(u32::MAX)), 1_048_576);
        assert_eq!(super::context_or_default(None), super::CONTEXT_TOKENS);
    }

    #[test]
    fn the_reason_a_model_did_not_load_is_said_plainly() {
        let say = |l: &str| super::why(&[l.to_string(), "0.1 E srv  server_run_i: exiting due to model loading error".into()]);
        assert!(say("0.1 E ggml_vulkan: Device memory allocation failed: ErrorOutOfDeviceMemory").contains("enough free memory"));
        assert!(say("0.1 E llama_model_load: error loading model: unknown model architecture: 'new'").contains("does not know"));
        assert!(say("0.1 E gguf_init_from_reader: failed to read key-value pairs").contains("Download it again"));
        assert!(say("0.1 E load: something odd in 'C:\\Users\\me\\x.gguf'").ends_with("something odd in"));
        assert!(super::why(&[]).contains("may be damaged"));
    }

    #[test]
    fn the_layers_on_the_card_are_read_from_the_log() {
        assert_eq!(super::placed_in("0.1 I load_tensors: offloaded 20/37 layers to GPU"), Some((20, 37)));
        assert_eq!(super::placed_in("0.1 I load_tensors: offloading 27 repeating layers to GPU"), None);
    }

    #[test]
    fn a_big_file_gets_longer_to_load() {
        assert_eq!(super::patience(600_000_000).as_secs(), 120);
        assert_eq!(super::patience(12_100_000_000).as_secs(), 480);
    }
}

#[cfg(test)]
mod missing_file_tests {
    // Review of model import: a remembered model whose file is gone must fail at once, not after two minutes.
    #[tokio::test]
    async fn a_missing_model_file_fails_at_once() {
        let t = std::time::Instant::now();
        let r = super::start(std::path::Path::new("llama-server-not-here"), std::path::Path::new("gone.gguf"), super::CONTEXT_TOKENS, None).await;
        assert_eq!(r.err().as_deref(), Some("Model file not found."));
        assert!(t.elapsed().as_secs() < 2);
    }
}
