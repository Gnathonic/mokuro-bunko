//! CPU and memory pressure as the live width tuner sees it ([`crate::live`]).
//!
//! A reading is all or nothing: every value the tuner needs, scoped to the limits
//! this process actually runs under, or an error saying what was missing. The tuner
//! classifies a reading as [`Pressure::Good`], [`Pressure::Bad`] or
//! [`Pressure::Unknown`], and only `Good` lets a pool grow past its planned width.
//! `Unknown` (missing, unreadable, unparsable, stale, ambiguous scope) is treated like
//! `Bad` for growing; neither ever stops the pool from narrowing.
//!
//! What is read, per platform:
//!
//! - **Linux, cgroup v2** (`/proc/self/cgroup` has only the `0::<path>` line): host
//!   `MemTotal` and `MemAvailable` (`/proc/meminfo`), this process's `VmRSS`
//!   (`/proc/self/status`), host CPU PSI `some avg10` (`/proc/pressure/cpu`). Then
//!   the process's own group `/sys/fs/cgroup/<path>`, which must be a v2 group
//!   (`cgroup.controllers`) that lists this process in `cgroup.procs`; its
//!   `cpu.pressure`; and, from it up to the mount root, each level's `memory.max`,
//!   `memory.high` (`max` = no limit) and `memory.current`. Headroom is the least of
//!   the host's and every level's limit minus usage. Inside a container with its own
//!   cgroup namespace the mount root is the container's group, so the container's
//!   limit is read; limits above the visible root are not, and the host's figures
//!   still bound the reading.
//! - **Linux, cgroup v1** (a `memory` controller line): the same host values, and the
//!   memory hierarchy under `/sys/fs/cgroup/memory/<path>` (`memory.limit_in_bytes`,
//!   `memory.usage_in_bytes`; a limit of 2⁶⁰ or more is no limit). v1 has no
//!   per-group CPU pressure: the host PSI is the CPU reading.
//! - **Linux, anything else**: a group path that does not resolve to a directory that
//!   lists this process (a container without its own cgroup namespace, a hidden or
//!   remapped mount), a level whose memory files are missing below the mount root,
//!   no PSI (a kernel booted without it), or no cgroup membership: `Unknown`.
//! - **Windows, macOS and other systems**: no scoped reading is taken; always
//!   `Unknown`, so a pool there never grows past its planned width
//!   ([`PRESSURE_READABLE`] lets the session see that at open).

use std::path::{Component, Path, PathBuf};
use std::time::Duration;

/// Whether this build can take a scoped pressure reading at all.
pub const PRESSURE_READABLE: bool = cfg!(target_os = "linux");

/// One complete reading. All figures are required.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Reading {
    /// CPU pressure, 0.0..=1.0 (the larger of the host's and the process group's).
    pub cpu_pressure: f64,
    /// Memory the process could still take, MiB (least headroom over every limit).
    pub available_mb: f64,
    /// The process's resident memory, MiB.
    pub rss_mb: f64,
    /// The tightest memory ceiling over the host and every limit, MiB.
    pub total_mb: f64,
}

/// A reading (or why there is none) and when it was taken, on the pipeline's clock.
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub at: Duration,
    pub reading: Result<Reading, String>,
}

/// What a sample says about growing the pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pressure {
    Good,
    Bad,
    Unknown,
}

/// The bounds a reading must be inside to be [`Pressure::Good`].
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// CPU pressure at or above this is `Bad`.
    pub max_cpu_pressure: f64,
    /// Less available memory than this (MiB) is `Bad`.
    pub min_available_mb: f64,
    /// RSS at or above this share of the ceiling is `Bad`.
    pub max_rss_fraction: f64,
    /// A sample older than this is `Unknown`.
    pub max_age: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_cpu_pressure: 0.6,
            min_available_mb: 512.0,
            max_rss_fraction: 0.75,
            max_age: Duration::from_secs(5),
        }
    }
}

impl Limits {
    /// Classify `sample` at `now`. A sample taken at or before `after` (a probe's
    /// start: the reading must postdate the change it judges), after `now`, or longer
    /// than `max_age` ago is `Unknown`, as is a failed or non-finite reading.
    pub fn classify(
        &self,
        sample: Option<&Sample>,
        now: Duration,
        after: Option<Duration>,
    ) -> Pressure {
        let Some(sample) = sample else {
            return Pressure::Unknown;
        };
        if after.is_some_and(|t| sample.at <= t)
            || sample.at > now
            || now - sample.at > self.max_age
        {
            return Pressure::Unknown;
        }
        let Ok(r) = &sample.reading else {
            return Pressure::Unknown;
        };
        let finite = [r.cpu_pressure, r.available_mb, r.rss_mb, r.total_mb]
            .iter()
            .all(|v| v.is_finite() && *v >= 0.0);
        if !finite || r.total_mb <= 0.0 {
            return Pressure::Unknown;
        }
        if r.cpu_pressure >= self.max_cpu_pressure
            || r.available_mb < self.min_available_mb
            || r.rss_mb / r.total_mb >= self.max_rss_fraction
        {
            Pressure::Bad
        } else {
            Pressure::Good
        }
    }
}

/// Take a reading on this machine (see the module docs for what each platform reads).
pub fn read_host() -> Result<Reading, String> {
    #[cfg(target_os = "linux")]
    {
        read_linux(
            Path::new("/proc"),
            Path::new("/sys/fs/cgroup"),
            std::process::id(),
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err("no scoped pressure reading on this platform".into())
    }
}

const MIB: f64 = 1024.0 * 1024.0;
/// cgroup v1 writes a huge page-aligned number for "no limit".
const V1_UNLIMITED: u64 = 1 << 60;

fn read(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))
}

fn kb_field(text: &str, key: &str, file: &str) -> Result<f64, String> {
    text.lines()
        .find(|l| l.starts_with(key))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|v| v.parse::<u64>().ok())
        .map(|kb| kb as f64 / 1024.0)
        .ok_or_else(|| format!("{file}: no {key}"))
}

/// `some avg10=` of a PSI file, as a share.
fn psi_some_avg10(text: &str) -> Option<f64> {
    let line = text.lines().find(|l| l.starts_with("some "))?;
    let v: f64 = line
        .split_whitespace()
        .find_map(|p| p.strip_prefix("avg10="))?
        .parse()
        .ok()?;
    (v.is_finite() && v >= 0.0).then_some(v / 100.0)
}

fn psi_file(path: &Path) -> Result<f64, String> {
    psi_some_avg10(&read(path)?).ok_or_else(|| format!("{}: no `some avg10`", path.display()))
}

fn bytes_file(path: &Path) -> Result<u64, String> {
    read(path)?
        .trim()
        .parse::<u64>()
        .map_err(|_| format!("{}: not a byte count", path.display()))
}

/// A `memory.max` / `memory.high` value: `None` is `max` (no limit).
fn limit_file(path: &Path) -> Result<Option<u64>, String> {
    let text = read(path)?;
    match text.trim() {
        "max" => Ok(None),
        v => v
            .parse::<u64>()
            .map(Some)
            .map_err(|_| format!("{}: not a limit", path.display())),
    }
}

/// `root` joined with a cgroup path, refusing anything that would leave `root`.
fn join_inside(root: &Path, rel: &str) -> Option<PathBuf> {
    let mut out = root.to_path_buf();
    for c in Path::new(rel.trim().trim_start_matches('/')).components() {
        match c {
            Component::Normal(seg) => out.push(seg),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(out)
}

/// `dir/cgroup.procs` lists `pid`: the group really is this process's.
fn lists_process(dir: &Path, pid: u32) -> Result<(), String> {
    let procs = read(&dir.join("cgroup.procs"))?;
    let me = pid.to_string();
    if procs.lines().any(|l| l.trim() == me) {
        Ok(())
    } else {
        Err(format!(
            "{} does not list this process (remapped or hidden cgroup)",
            dir.display()
        ))
    }
}

/// The directories from `leaf` up to and including `root`.
fn levels(leaf: &Path, root: &Path) -> Vec<PathBuf> {
    leaf.ancestors()
        .take_while(|d| d.starts_with(root))
        .map(Path::to_path_buf)
        .collect()
}

/// A Linux reading under `proc_root` (`/proc`) and `cgroup_root` (`/sys/fs/cgroup`)
/// for process `pid`.
pub(crate) fn read_linux(
    proc_root: &Path,
    cgroup_root: &Path,
    pid: u32,
) -> Result<Reading, String> {
    let meminfo = read(&proc_root.join("meminfo"))?;
    let mut total = kb_field(&meminfo, "MemTotal:", "meminfo")?;
    let mut available = kb_field(&meminfo, "MemAvailable:", "meminfo")?;
    let rss = kb_field(&read(&proc_root.join("self/status"))?, "VmRSS:", "status")?;
    let mut cpu = psi_file(&proc_root.join("pressure/cpu"))?;

    let membership = read(&proc_root.join("self/cgroup"))?;
    let mut v2: Option<&str> = None;
    let mut v1_memory: Option<&str> = None;
    for line in membership.lines() {
        let mut parts = line.splitn(3, ':');
        let (Some(id), Some(ctrls), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if id == "0" && ctrls.is_empty() {
            v2 = Some(path);
        } else if ctrls.split(',').any(|c| c == "memory") {
            v1_memory = Some(path);
        }
    }
    let mut limit = |cap: u64, used: u64| {
        total = total.min(cap as f64 / MIB);
        available = available.min(cap.saturating_sub(used) as f64 / MIB);
    };

    if let Some(rel) = v1_memory {
        let root = cgroup_root.join("memory");
        let leaf = join_inside(&root, rel).ok_or("cgroup path leaves the mount")?;
        lists_process(&leaf, pid)?;
        for dir in levels(&leaf, &root) {
            let cap = bytes_file(&dir.join("memory.limit_in_bytes"))?;
            let used = bytes_file(&dir.join("memory.usage_in_bytes"))?;
            if cap < V1_UNLIMITED {
                limit(cap, used);
            }
        }
    } else if let Some(rel) = v2 {
        let leaf = join_inside(cgroup_root, rel).ok_or("cgroup path leaves the mount")?;
        if !leaf.join("cgroup.controllers").is_file() {
            return Err(format!("{} is not a cgroup v2 group", leaf.display()));
        }
        lists_process(&leaf, pid)?;
        // The true root group has neither the memory files nor `cpu.pressure`; every
        // group below it has both once the memory controller reaches the process.
        let true_root = |d: &Path| d == cgroup_root && !d.join("memory.current").exists();
        if !true_root(&leaf) {
            cpu = cpu.max(psi_file(&leaf.join("cpu.pressure"))?);
        }
        for dir in levels(&leaf, cgroup_root) {
            if true_root(&dir) {
                continue;
            }
            let used = bytes_file(&dir.join("memory.current"))?;
            for file in ["memory.max", "memory.high"] {
                if let Some(cap) = limit_file(&dir.join(file))? {
                    limit(cap, used);
                }
            }
        }
    } else {
        return Err("no cgroup membership in /proc/self/cgroup".into());
    }
    Ok(Reading {
        cpu_pressure: cpu,
        available_mb: available,
        rss_mb: rss,
        total_mb: total,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PID: u32 = 4242;
    const GIB: u64 = 1 << 30;

    struct Host {
        dir: tempfile::TempDir,
    }

    impl Host {
        /// A host with 16 GiB, 8 GiB available, a 1 GiB RSS and 10% CPU pressure.
        fn new(membership: &str) -> Self {
            let h = Host {
                dir: tempfile::tempdir().unwrap(),
            };
            h.put(
                "proc/meminfo",
                "MemTotal: 16777216 kB\nMemAvailable: 8388608 kB\n",
            );
            h.put("proc/self/status", "Name: x\nVmRSS: 1048576 kB\n");
            h.put(
                "proc/pressure/cpu",
                "some avg10=10.00 avg60=0 avg300=0 total=0\n",
            );
            h.put("proc/self/cgroup", membership);
            h
        }

        fn put(&self, rel: &str, text: &str) {
            let p = self.dir.path().join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }

        fn rm(&self, rel: &str) {
            std::fs::remove_file(self.dir.path().join(rel)).unwrap();
        }

        /// A v2 group at `cg/<rel>` with the given limit and usage, listing `procs`.
        fn v2_group(&self, rel: &str, max: &str, high: &str, current: u64, procs: &str) {
            let d = format!("cg/{rel}");
            self.put(&format!("{d}/cgroup.controllers"), "cpu memory\n");
            self.put(&format!("{d}/cgroup.procs"), procs);
            self.put(&format!("{d}/memory.max"), max);
            self.put(&format!("{d}/memory.high"), high);
            self.put(&format!("{d}/memory.current"), &current.to_string());
            self.put(&format!("{d}/cpu.pressure"), "some avg10=5.00 avg60=0\n");
        }

        fn read(&self) -> Result<Reading, String> {
            read_linux(
                &self.dir.path().join("proc"),
                &self.dir.path().join("cg"),
                PID,
            )
        }
    }

    /// A v2 host with the process in `/app/work` under a 2 GiB limit on `/app`.
    fn nested_v2() -> Host {
        let h = Host::new("0::/app/work\n");
        h.put("cg/cgroup.controllers", "cpu memory\n");
        h.put("cg/cgroup.procs", "1\n");
        h.v2_group("app", &(2 * GIB).to_string(), "max", GIB + GIB / 2, "\n");
        h.v2_group("app/work", "max", "max", GIB + GIB / 2, &format!("{PID}\n"));
        h
    }

    #[test]
    fn a_nested_v2_limit_bounds_the_headroom() {
        let r = nested_v2().read().unwrap();
        assert_eq!(r.total_mb, 2048.0);
        assert_eq!(r.available_mb, 512.0, "2 GiB limit, 1.5 GiB used");
        assert_eq!(r.rss_mb, 1024.0);
        assert_eq!(r.cpu_pressure, 0.1);
        assert_eq!(
            Limits::default().classify(
                Some(&Sample {
                    at: Duration::ZERO,
                    reading: Ok(r)
                }),
                Duration::ZERO,
                None
            ),
            Pressure::Good
        );
    }

    /// Every missing or unreadable part of the scoped reading makes the whole reading
    /// fail, however healthy the host figures are (I6, N6).
    type Break = Box<dyn Fn(&Host)>;

    #[test]
    fn any_missing_part_fails_the_reading() {
        let cases: Vec<(&str, Break)> = vec![
            (
                "leaf usage",
                Box::new(|h| h.rm("cg/app/work/memory.current")),
            ),
            ("parent limit", Box::new(|h| h.rm("cg/app/memory.max"))),
            ("parent high", Box::new(|h| h.rm("cg/app/memory.high"))),
            ("parent usage", Box::new(|h| h.rm("cg/app/memory.current"))),
            (
                "leaf cpu psi",
                Box::new(|h| h.rm("cg/app/work/cpu.pressure")),
            ),
            ("host psi", Box::new(|h| h.rm("proc/pressure/cpu"))),
            ("membership", Box::new(|h| h.rm("proc/self/cgroup"))),
            ("rss", Box::new(|h| h.put("proc/self/status", "Name: x\n"))),
            (
                "garbled limit",
                Box::new(|h| h.put("cg/app/memory.max", "lots\n")),
            ),
            (
                "unlisted process",
                Box::new(|h| h.put("cg/app/work/cgroup.procs", "1\n2\n")),
            ),
            (
                "remapped root",
                Box::new(|h| h.put("proc/self/cgroup", "0::/docker/abc/app/work\n")),
            ),
            (
                "escaping path",
                Box::new(|h| h.put("proc/self/cgroup", "0::/app/../../etc\n")),
            ),
            (
                "no membership line",
                Box::new(|h| h.put("proc/self/cgroup", "garbage\n")),
            ),
            (
                "not a v2 mount",
                Box::new(|h| h.rm("cg/app/work/cgroup.controllers")),
            ),
        ];
        for (name, break_it) in cases {
            let h = nested_v2();
            break_it(&h);
            assert!(h.read().is_err(), "{name} must fail the reading");
        }
    }

    #[test]
    fn the_true_v2_root_and_v1_hierarchies_read() {
        // The process in the true root group: host figures only.
        let h = Host::new("0::/\n");
        h.put("cg/cgroup.controllers", "cpu memory\n");
        h.put("cg/cgroup.procs", &format!("1\n{PID}\n"));
        let r = h.read().unwrap();
        assert_eq!((r.total_mb, r.available_mb), (16384.0, 8192.0));

        // v1: a 4 GiB limit with 3.5 GiB used under an unlimited root.
        let h = Host::new("5:memory:/svc\n4:cpu:/svc\n");
        h.put("cg/memory/cgroup.procs", "1\n");
        h.put(
            "cg/memory/memory.limit_in_bytes",
            &(V1_UNLIMITED + 1).to_string(),
        );
        h.put("cg/memory/memory.usage_in_bytes", &(9 * GIB).to_string());
        h.put("cg/memory/svc/cgroup.procs", &format!("{PID}\n"));
        h.put(
            "cg/memory/svc/memory.limit_in_bytes",
            &(4 * GIB).to_string(),
        );
        h.put(
            "cg/memory/svc/memory.usage_in_bytes",
            &(7 * GIB / 2).to_string(),
        );
        let r = h.read().unwrap();
        assert_eq!((r.total_mb, r.available_mb), (4096.0, 512.0));
        h.rm("cg/memory/memory.usage_in_bytes");
        assert!(h.read().is_err(), "a v1 level without usage fails");
    }

    #[test]
    fn classification_fails_closed() {
        let l = Limits::default();
        let ok = Reading {
            cpu_pressure: 0.1,
            available_mb: 4096.0,
            rss_mb: 100.0,
            total_mb: 8192.0,
        };
        let s = |at: u64, reading: Result<Reading, String>| Sample {
            at: Duration::from_secs(at),
            reading,
        };
        let at = |secs| Duration::from_secs(secs);
        assert_eq!(l.classify(None, at(10), None), Pressure::Unknown);
        assert_eq!(
            l.classify(Some(&s(10, Ok(ok))), at(10), None),
            Pressure::Good
        );
        assert_eq!(
            l.classify(Some(&s(4, Ok(ok))), at(10), None),
            Pressure::Unknown,
            "stale"
        );
        assert_eq!(
            l.classify(Some(&s(11, Ok(ok))), at(10), None),
            Pressure::Unknown,
            "future"
        );
        assert_eq!(
            l.classify(Some(&s(9, Ok(ok))), at(10), Some(at(9))),
            Pressure::Unknown,
            "not after"
        );
        assert_eq!(
            l.classify(Some(&s(10, Ok(ok))), at(10), Some(at(9))),
            Pressure::Good
        );
        assert_eq!(
            l.classify(Some(&s(10, Err("x".into()))), at(10), None),
            Pressure::Unknown
        );
        let nan = Reading {
            cpu_pressure: f64::NAN,
            ..ok
        };
        assert_eq!(
            l.classify(Some(&s(10, Ok(nan))), at(10), None),
            Pressure::Unknown
        );
        for bad in [
            Reading {
                cpu_pressure: 0.6,
                ..ok
            },
            Reading {
                available_mb: 511.0,
                ..ok
            },
            Reading {
                rss_mb: 6144.0,
                ..ok
            },
        ] {
            assert_eq!(
                l.classify(Some(&s(10, Ok(bad))), at(10), None),
                Pressure::Bad
            );
        }
    }
}
