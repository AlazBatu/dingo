//! How busy this computer is, and which sessions make it so.
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use serde_json::{json, Value};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

/// Above this the computer itself feels slow.
const BUSY_CPU: f32 = 90.0;
const LOW_MEMORY_SHARE: f64 = 0.08;

#[derive(Debug, Default, PartialEq)]
struct Share {
    cpu: f32,
    memory: u64,
}

/// One process, reduced to what the sums need.
struct Process {
    parent: Option<Pid>,
    run: Option<String>,
    cpu: f32,
    memory: u64,
}

/// Adds up what each session uses. Some programs hide their environment, so a process without
/// a session of its own belongs to that of the nearest parent that has one.
fn by_run(processes: &HashMap<Pid, Process>) -> HashMap<&str, Share> {
    let mut runs: HashMap<&str, Share> = HashMap::new();
    for process in processes.values() {
        let mut at = Some(process);
        let mut steps = 0;
        while let Some(p) = at.filter(|p| p.run.is_none() && steps < 32) {
            at = p.parent.and_then(|pid| processes.get(&pid));
            steps += 1;
        }
        if let Some(run) = at.and_then(|p| p.run.as_deref()) {
            let share = runs.entry(run).or_default();
            share.cpu += process.cpu;
            share.memory += process.memory;
        }
    }
    runs
}

/// CPU use is measured since the last call, so the first answer has none.
pub fn read() -> Result<Value, String> {
    static SYSTEM: OnceLock<Mutex<Option<System>>> = OnceLock::new();
    let mut kept = SYSTEM
        .get_or_init(Default::default)
        .lock()
        .map_err(|_| "load reading failed")?;
    let measured = kept.is_some();
    if kept.is_none() {
        *kept = Some(System::new().map_err(|e| e.to_string())?);
    }
    let system = kept.as_mut().ok_or("load reading failed")?;
    system.refresh_cpu_usage();
    system.refresh_memory();
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing()
            .with_cpu()
            .with_memory()
            .with_environ(UpdateKind::OnlyIfNotSet),
    );
    let cores = system.cpus().len().max(1) as f32;
    let processes: HashMap<Pid, Process> = system
        .processes()
        .iter()
        // Linux lists threads too, which would count twice.
        .filter(|(_, p)| p.thread_kind().is_none())
        .map(|(pid, p)| {
            let run = p.environ().iter().find_map(|v| {
                let id = v.to_str()?.strip_prefix("DINGO_RUN_ID=")?;
                (!id.is_empty()).then(|| id.to_owned())
            });
            let process = Process {
                parent: p.parent(),
                run,
                cpu: p.cpu_usage() / cores,
                memory: p.memory(),
            };
            (*pid, process)
        })
        .collect();
    let mut runs: Vec<Value> = by_run(&processes)
        .into_iter()
        .map(|(run, s)| json!({"run_id": run, "cpu": s.cpu.round(), "memory": s.memory}))
        .collect();
    runs.sort_by_key(|r| std::cmp::Reverse(r["memory"].as_u64()));
    let (cpu, total) = (system.global_cpu_usage(), system.total_memory());
    let free = system.available_memory();
    let low_memory = total > 0 && (free as f64) < total as f64 * LOW_MEMORY_SHARE;
    Ok(json!({
        "measured": measured, "cpu": cpu.round(), "memory": total.saturating_sub(free),
        "memory_total": total, "busy": measured && cpu >= BUSY_CPU, "low_memory": low_memory,
        "runs": runs,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_counts_for_the_session_that_started_it() {
        let process = |parent: Option<u32>, run: Option<&str>, memory| Process {
            parent: parent.map(Pid::from_u32),
            run: run.map(str::to_owned),
            cpu: 1.0,
            memory,
        };
        let all = HashMap::from([
            (Pid::from_u32(1), process(None, None, 1000)),
            (Pid::from_u32(2), process(Some(1), Some("a"), 10)),
            (Pid::from_u32(3), process(Some(2), None, 20)),
            (Pid::from_u32(4), process(Some(3), Some("b"), 5)),
            // Two processes that name each other as parent must not hang.
            (Pid::from_u32(8), process(Some(9), None, 7)),
            (Pid::from_u32(9), process(Some(8), None, 7)),
        ]);
        let runs = by_run(&all);
        assert_eq!(runs.len(), 2);
        assert_eq!(
            runs["a"],
            Share {
                cpu: 2.0,
                memory: 30
            }
        );
        assert_eq!(
            runs["b"],
            Share {
                cpu: 1.0,
                memory: 5
            }
        );
    }
}
