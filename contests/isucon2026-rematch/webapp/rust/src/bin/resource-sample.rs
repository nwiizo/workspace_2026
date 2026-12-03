//! LinuxのアプリRSSとcgroup内訳を低頻度で記録する。ヒープ割当stackのprofilerではない。
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn values(path: impl AsRef<Path>) -> HashMap<String, u64> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            Some((
                fields.next()?.trim_end_matches(':').to_owned(),
                fields.next()?.parse().ok()?,
            ))
        })
        .collect()
}

fn main() -> std::io::Result<()> {
    let samples: usize = std::env::args()
        .nth(1)
        .and_then(|value| value.parse().ok())
        .unwrap_or(85);
    let group = Path::new("/sys/fs/cgroup/system.slice/isureal-rust.service");
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    writeln!(
        out,
        "epoch_ms\tpid\trss_kib\tanon_kib\tfile_kib\thwm_kib\tvm_peak_kib\tswap_kib\tcgroup_bytes\tcgroup_peak_bytes\tcg_anon_bytes\tcg_file_bytes\tcg_sock_bytes\tcg_slab_bytes"
    )?;
    for _ in 0..samples {
        let pid = std::fs::read_to_string(group.join("cgroup.procs"))
            .unwrap_or_default()
            .lines()
            .next()
            .unwrap_or("0")
            .to_owned();
        let process = values(format!("/proc/{pid}/status"));
        let memory = values(group.join("memory.stat"));
        let current = std::fs::read_to_string(group.join("memory.current")).unwrap_or_default();
        let peak = std::fs::read_to_string(group.join("memory.peak")).unwrap_or_default();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        write!(out, "{now}\t{pid}")?;
        for key in ["VmRSS", "RssAnon", "RssFile", "VmHWM", "VmPeak", "VmSwap"] {
            write!(out, "\t{}", process.get(key).copied().unwrap_or(0))?;
        }
        write!(
            out,
            "\t{}\t{}",
            current.trim().parse::<u64>().unwrap_or(0),
            peak.trim().parse::<u64>().unwrap_or(0)
        )?;
        for key in ["anon", "file", "sock", "slab"] {
            write!(out, "\t{}", memory.get(key).copied().unwrap_or(0))?;
        }
        writeln!(out)?;
        out.flush()?;
        std::thread::sleep(Duration::from_secs(1));
    }
    Ok(())
}
