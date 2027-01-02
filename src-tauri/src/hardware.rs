// What this computer has and how busy it is, for the Hardware page and for picking models that fit (owner, 2026-12-31).
// Graphics cards come from the engine itself, so the page shows the ones a model can really use.
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use crate::Shared;

fn output(cmd: &mut Command, limit: Duration) -> Option<String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut pipe = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = std::io::Read::read_to_end(&mut pipe, &mut s);
        String::from_utf8_lossy(&s).into_owned()
    });
    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(s)) => return s.success().then(|| reader.join().ok()).flatten(),
            Ok(None) if start.elapsed() < limit => std::thread::sleep(Duration::from_millis(25)),
            // A driver that hangs must not hang the page.
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

// "  Vulkan0: NVIDIA GeForce RTX 2070 SUPER (8192 MiB, 7380 MiB free)"
fn devices(said: &str) -> Vec<Value> {
    let line = regex::Regex::new(r"^\s+(\w+): (.+) \((\d+) MiB, (\d+) MiB free\)\s*$").unwrap();
    said.lines()
        .filter_map(|l| line.captures(l))
        .map(|c| {
            let mib = |i: usize| c[i].parse::<u64>().unwrap_or(0) * 1_048_576;
            // Apple's chips and most built-in graphics use the computer's own memory.
            let shared = c[1].starts_with("MTL") || (["intel", "radeon(tm) graphics", "adreno"].iter().any(|n| c[2].to_lowercase().contains(n)) && !c[2].contains("Arc"));
            json!({ "name": &c[2], "memory": mib(3), "free": mib(4), "shared": shared })
        })
        .collect()
}

pub fn gpus(binary: &Path) -> Vec<Value> {
    output(Command::new(binary).arg("--list-devices"), Duration::from_secs(10)).map(|s| devices(&s)).unwrap_or_default()
}

// The card's own numbers: how busy (0 to 100) and how much of its memory is used. None: the driver does not say.
fn gpu_now() -> (Option<f64>, Option<u64>) {
    // shortcut: a Mac or an NVIDIA card on Linux is asked through a small program every two seconds, use their libraries if that costs battery.
    // Windows' own counters first: they start no program, and asking them does not wake a sleeping card.
    #[cfg(windows)]
    if let (Some(busy), used) = counters::look() {
        return (Some(busy), used);
    }
    if let Some((busy, used)) = output(
        Command::new("nvidia-smi").args(["--query-gpu=utilization.gpu,memory.used", "--format=csv,noheader,nounits"]),
        Duration::from_secs(3),
    )
    .and_then(|s| nvidia(&s))
    {
        return (Some(busy), Some(used));
    }
    #[cfg(target_os = "macos")]
    if let Some(s) = output(Command::new("ioreg").args(["-r", "-d", "1", "-w", "0", "-c", "IOAccelerator"]), Duration::from_secs(3)) {
        let n = |k: &str| s.split(&format!("\"{k}\"=")).nth(1).and_then(|x| x.split(|c: char| !c.is_ascii_digit()).next()?.parse::<f64>().ok());
        return (n("Device Utilization %"), n("In use system memory").map(|x| x as u64));
    }
    #[cfg(target_os = "linux")]
    for card in 0..4 {
        let read = |f: &str| std::fs::read_to_string(format!("/sys/class/drm/card{card}/device/{f}")).ok()?.trim().parse::<f64>().ok();
        if let Some(busy) = read("gpu_busy_percent") {
            return (Some(busy), read("mem_info_vram_used").map(|x| x as u64));
        }
    }
    (None, None)
}

// "37, 5120", one line for each card: the busiest one is the one at work.
fn nvidia(s: &str) -> Option<(f64, u64)> {
    s.lines()
        .filter_map(|l| {
            let (a, b) = l.split_once(',')?;
            Some((a.trim().parse::<f64>().ok()?, b.trim().parse::<u64>().ok()? * 1_048_576))
        })
        .max_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)))
}

// Windows' counters for every make of card, by their English names in any language of Windows.
#[cfg(windows)]
mod counters {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use windows_sys::Win32::System::Performance::*;
    use windows_sys::core::w;

    // The query stays open: how busy an engine was is told from two looks.
    static QUERY: Mutex<Option<(isize, isize, isize)>> = Mutex::new(None);

    fn open() -> Option<(isize, isize, isize)> {
        let (mut q, mut busy, mut used) = (0, 0, 0);
        unsafe {
            if PdhOpenQueryW(std::ptr::null(), 0, &mut q) != 0 {
                return None;
            }
            let ok = PdhAddEnglishCounterW(q, w!("\\GPU Engine(*)\\Utilization Percentage"), 0, &mut busy) == 0
                && PdhAddEnglishCounterW(q, w!("\\GPU Adapter Memory(*)\\Dedicated Usage"), 0, &mut used) == 0;
            if !ok {
                PdhCloseQuery(q);
                return None;
            }
        }
        Some((q, busy, used))
    }

    fn values(counter: isize) -> Vec<(String, f64)> {
        let (mut bytes, mut count) = (0u32, 0u32);
        unsafe {
            if PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut bytes, &mut count, std::ptr::null_mut()) != PDH_MORE_DATA {
                return vec![];
            }
            // The names stand behind the items in the same memory. u64, so that it is aligned for both.
            let mut buf = vec![0u64; bytes as usize / 8 + 1];
            let items = buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W;
            if PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut bytes, &mut count, items) != 0 {
                return vec![];
            }
            std::slice::from_raw_parts(items, count as usize)
                .iter()
                .filter(|i| i.FmtValue.CStatus <= PDH_CSTATUS_NEW_DATA)
                .map(|i| {
                    let len = (0..).take_while(|&n| *i.szName.add(n) != 0).count();
                    (String::from_utf16_lossy(std::slice::from_raw_parts(i.szName, len)), i.FmtValue.Anonymous.doubleValue)
                })
                .collect()
        }
    }

    // The busiest kind of engine, all programs together, and the most memory in use on one card.
    pub fn look() -> (Option<f64>, Option<u64>) {
        let Ok(mut kept) = QUERY.lock() else { return (None, None) };
        if kept.is_none() {
            *kept = open();
        }
        let Some((q, busy, used)) = *kept else { return (None, None) };
        if unsafe { PdhCollectQueryData(q) } != 0 {
            return (None, None);
        }
        let mut kinds: HashMap<String, f64> = HashMap::new();
        for (name, v) in values(busy) {
            *kinds.entry(name.split("engtype_").nth(1).unwrap_or("").into()).or_default() += v;
        }
        let most = |v: Vec<f64>| v.into_iter().max_by(f64::total_cmp);
        (most(kinds.into_values().collect()).map(|x| x.min(100.0)), most(values(used).into_iter().map(|x| x.1).collect()).map(|x| x as u64).filter(|x| *x > 0))
    }
}

const PAST: usize = 60;
const EVERY: Duration = Duration::from_secs(2);

// sys is kept between looks: how busy a processor is can only be told from two of them.
#[derive(Default)]
pub struct Watch {
    sys: Mutex<Option<sysinfo::System>>,
    last: Mutex<Option<(std::time::Instant, Value)>>,
    past: Mutex<std::collections::VecDeque<Value>>,
}

static CARDS: std::sync::OnceLock<Vec<Value>> = std::sync::OnceLock::new();

// The engine says it put every layer on the graphics card also where there is none (seen on a Snapdragon laptop).
fn really_on(said: Option<(u32, u32)>, cards: Option<&Vec<Value>>) -> Option<(u32, u32)> {
    said.map(|(on, all)| if cards.is_some_and(|c| c.is_empty()) { (0, all) } else { (on, all) })
}

#[tauri::command(async)]
pub fn hardware(shared: tauri::State<'_, Arc<Shared>>) -> Value {
    let mut sys = sysinfo::System::new();
    sys.refresh_memory();
    sys.refresh_cpu_all();
    json!({
        "cpu": sys.cpus().first().map(|c| c.brand().trim().to_string()).unwrap_or_default(),
        "threads": sys.cpus().len(),
        "cores": sys.physical_core_count(),
        "memory": sys.total_memory(),
        "gpus": CARDS.get_or_init(|| gpus(&crate::llama::binary_in(&shared.resource_dir))),
    })
}

async fn look(shared: &Shared, watch: &Watch) -> Result<Value, String> {
    // Two looks right after each other would say nothing about the time between them.
    if let Some((_, v)) = watch.last.lock().map_err(|e| e.to_string())?.as_ref().filter(|(at, _)| at.elapsed() < Duration::from_millis(400)) {
        return Ok(v.clone());
    }
    let (pid, layers) = {
        let st = shared.state.lock().await;
        (st.server.as_ref().map(|s| s.pid()), st.server.as_ref().and_then(|s| s.on_gpu()))
    };
    let card = tokio::task::spawn_blocking(gpu_now);
    let mut out = {
        let mut kept = watch.sys.lock().map_err(|e| e.to_string())?;
        let sys = kept.get_or_insert_with(sysinfo::System::new);
        sys.refresh_memory();
        sys.refresh_cpu_usage();
        let mut own = None;
        if let Some(pid) = pid.map(sysinfo::Pid::from_u32) {
            sys.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);
            own = sys.process(pid).map(|p| p.memory());
        }
        json!({ "cpu": sys.global_cpu_usage(), "memory": sys.used_memory(), "model": own, "layers": really_on(layers, CARDS.get()) })
    };
    let (busy, used) = card.await.unwrap_or((None, None));
    out["gpu"] = json!(busy);
    out["vram"] = json!(used);
    *watch.last.lock().map_err(|e| e.to_string())? = Some((std::time::Instant::now(), out.clone()));
    Ok(out)
}

// From the start of the app, so the graphs are full when the page opens (owner, 2027-01-01).
pub async fn record(app: tauri::AppHandle) {
    use tauri::Manager;
    let (shared, watch) = (app.state::<Arc<Shared>>(), app.state::<Watch>());
    // The first look has nothing to compare with.
    let _ = look(&shared, &watch).await;
    loop {
        tokio::time::sleep(EVERY).await;
        if let (Ok(v), Ok(mut past)) = (look(&shared, &watch).await, watch.past.lock()) {
            past.push_back(v);
            while past.len() > PAST {
                past.pop_front();
            }
        }
    }
}

#[tauri::command]
pub async fn hardware_now(shared: tauri::State<'_, Arc<Shared>>, watch: tauri::State<'_, Watch>) -> Result<Value, String> {
    look(&shared, &watch).await
}

// The last two minutes, oldest first.
#[tauri::command]
pub fn hardware_past(watch: tauri::State<'_, Watch>) -> Vec<Value> {
    watch.past.lock().map(|p| p.iter().cloned().collect()).unwrap_or_default()
}

// A model file's own numbers before it starts, for the context that fits.
#[tauri::command(async)]
pub fn model_facts(p: tauri::State<'_, crate::phone::Phone>, path: String) -> Result<Value, String> {
    Ok(crate::gguf::facts(&p.path(&path)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn the_card_says_how_busy_it_is() {
        counters::look();
        std::thread::sleep(Duration::from_millis(500));
        let (busy, used) = counters::look();
        println!("{busy:?} {used:?}");
        // A build machine has no card.
        assert!(busy.is_none_or(|b| (0.0..=100.0).contains(&b)));
    }

    #[test]
    fn cards_are_read_from_what_the_engine_lists() {
        let d = devices("Available devices:\n  Vulkan0: NVIDIA GeForce RTX 2070 SUPER (8192 MiB, 7380 MiB free)\n  Vulkan1: Intel(R) UHD Graphics 630 (8000 MiB, 7000 MiB free)\n");
        assert_eq!((d.len(), &d[0]["name"], &d[0]["shared"], &d[1]["shared"]), (2, &json!("NVIDIA GeForce RTX 2070 SUPER"), &json!(false), &json!(true)));
        assert_eq!(d[0]["memory"], json!(8_589_934_592u64));
        assert!(devices("Available devices:\n  (none)\n").is_empty());
    }

    #[test]
    fn no_layers_are_on_a_card_that_is_not_there() {
        assert_eq!(really_on(Some((25, 25)), Some(&vec![])), Some((0, 25)));
        assert_eq!(really_on(Some((20, 37)), Some(&vec![json!({})])), Some((20, 37)));
        assert_eq!(really_on(Some((20, 37)), None), Some((20, 37)));
    }

    #[test]
    fn the_busiest_nvidia_card_counts() {
        assert_eq!(nvidia("3, 200\n88, 5120\n"), Some((88.0, 5120 * 1_048_576)));
        assert_eq!(nvidia("[N/A], 10"), None);
    }

    #[test]
    fn a_program_that_hangs_is_ended() {
        let t = std::time::Instant::now();
        let mut c = if cfg!(windows) { Command::new("ping") } else { Command::new("sleep") };
        let c = if cfg!(windows) { c.args(["-n", "20", "127.0.0.1"]) } else { c.arg("20") };
        assert_eq!(output(c, Duration::from_millis(300)), None);
        assert!(t.elapsed().as_secs() < 5);
    }
}
