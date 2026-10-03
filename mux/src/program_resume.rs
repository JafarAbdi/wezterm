//! OSC 7577 Program Resume Protocol (rev 0.6) verification and per-pane state.

use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};

pub const TOKEN_ENV: &str = "OSC7577_TOKEN";
const TIME_WINDOW_SECS: u64 = 60;
const MAX_ARGV_LEN: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResumeCwd {
    Explicit(String),
    Observed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessOwner {
    pub pid: u32,
    pub start_time: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeRecord {
    pub argv: Vec<String>,
    pub cwd: Option<ResumeCwd>,
    pub owner: ProcessOwner,
}

#[derive(Debug, Clone)]
pub(crate) struct OwnerInfo {
    pub uid: u32,
    pub tty_nr: u64,
    pub start_time: u64,
    pub cwd: Option<String>,
}

pub(crate) trait ProcessProbe {
    fn now_secs(&self) -> u64;
    fn effective_uid(&self) -> u32;
    fn owner_info(&self, pid: u32) -> Option<OwnerInfo>;
}

pub(crate) struct OsProbe;

impl ProcessProbe for OsProbe {
    fn now_secs(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }

    fn effective_uid(&self) -> u32 {
        #[cfg(unix)]
        {
            unsafe { libc::geteuid() as u32 }
        }
        #[cfg(not(unix))]
        {
            0
        }
    }

    fn owner_info(&self, pid: u32) -> Option<OwnerInfo> {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            let proc_dir = format!("/proc/{pid}");
            let uid = std::fs::metadata(&proc_dir).ok()?.uid();
            let stat = std::fs::read_to_string(format!("{proc_dir}/stat")).ok()?;
            let after_comm = stat.rfind(')')?.checked_add(2)?;
            let fields: Vec<&str> = stat.get(after_comm..)?.split_whitespace().collect();
            // After `(comm) `, index 0 is field 3 (state), 4 is field 7 (tty_nr),
            // 19 is field 22 (starttime).
            let tty_nr = fields.get(4)?.parse::<i32>().ok()? as u32 as u64;
            let start_time = fields.get(19)?.parse::<u64>().ok()?;
            let cwd = std::fs::read_link(format!("{proc_dir}/cwd"))
                .ok()
                .and_then(|p| p.into_os_string().into_string().ok());
            Some(OwnerInfo {
                uid,
                tty_nr,
                start_time,
                cwd,
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = pid;
            None
        }
    }
}

/// Generate a 32-character CSPRNG token over `[A-Za-z0-9_-]`.
/// Returns `None` outside Linux or if `geteuid() == 0`.
pub fn generate_token() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use std::io::Read;
        if unsafe { libc::geteuid() } == 0 {
            return None;
        }
        let mut bytes = [0u8; 24];
        std::fs::File::open("/dev/urandom")
            .ok()?
            .read_exact(&mut bytes)
            .ok()?;
        Some(URL_SAFE_NO_PAD.encode(bytes))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Read the device id (`st_rdev`) of a pty slave path (e.g. `/dev/pts/3`).
pub fn pty_rdev(tty_name: Option<&std::path::Path>) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(tty_name?).ok().map(|m| m.rdev())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = tty_name;
        None
    }
}

#[derive(Debug, Default)]
pub struct ProgramResumeState {
    token: Option<String>,
    pty_rdev: Option<u64>,
    record: Option<ResumeRecord>,
    last_accepted_time: u64,
}

impl ProgramResumeState {
    pub fn new(pty_rdev: Option<u64>) -> Self {
        Self {
            token: None,
            pty_rdev,
            record: None,
            last_accepted_time: 0,
        }
    }

    pub fn set_token(&mut self, token: String) {
        self.token = Some(token);
    }

    pub fn handle_report(&mut self, body: &[u8]) {
        self.handle_report_with(body, &OsProbe);
    }

    /// Returns a clone of the current record if its owning process is still
    /// alive with the same start time; otherwise drops the record.
    pub fn live_record(&mut self) -> Option<ResumeRecord> {
        self.live_record_with(&OsProbe)
    }

    pub(crate) fn live_record_with(&mut self, probe: &dyn ProcessProbe) -> Option<ResumeRecord> {
        let rec = self.record.as_ref()?;
        let alive = probe
            .owner_info(rec.owner.pid)
            .is_some_and(|info| info.start_time == rec.owner.start_time);
        if alive {
            Some(rec.clone())
        } else {
            self.record = None;
            None
        }
    }

    pub(crate) fn handle_report_with(&mut self, body: &[u8], probe: &dyn ProcessProbe) {
        // Step 1: Ignore if no token, query `?`, or invalid/missing trailing MAC.
        let Some(token) = self.token.as_deref() else {
            return;
        };
        if body == b"?" {
            return;
        }
        let Some((before_mac, mac_hex)) = split_trailing_mac(body) else {
            return;
        };
        if !verify_mac(before_mac, token.as_bytes(), mac_hex) {
            return;
        }

        // Step 2: Ignore if `time` is missing, malformed, outside ±60s, or older
        // than `last_accepted_time` (checked before reject so stale invalid
        // reports cannot clear a newer record).
        let Some(time) = extract_time(before_mac) else {
            return;
        };
        let now = probe.now_secs();
        if time.abs_diff(now) > TIME_WINDOW_SECS || time < self.last_accepted_time {
            return;
        }

        // Step 3: Parse remaining keys and validate owner; reject clears the
        // pane's record iff its owner matches.
        let owner_info = extract_pid(before_mac).and_then(|pid| {
            probe.owner_info(pid).map(|info| {
                (
                    ProcessOwner {
                        pid,
                        start_time: info.start_time,
                    },
                    info,
                )
            })
        });

        let owner = owner_info.as_ref().map(|(o, _)| *o);
        let reject = |record: &mut Option<ResumeRecord>| {
            if let (Some(rec), Some(owner)) = (record.as_ref(), owner) {
                if rec.owner == owner {
                    *record = None;
                }
            }
        };

        let Ok(fields) = parse_body(before_mac) else {
            reject(&mut self.record);
            return;
        };
        let Some((owner, info)) = owner_info else {
            return;
        };
        if info.uid != probe.effective_uid() || self.pty_rdev != Some(info.tty_nr) {
            reject(&mut self.record);
            return;
        }

        // Step 4: Accept.
        self.last_accepted_time = time;
        match fields.action {
            Action::Clear => {
                if self.record.as_ref().is_some_and(|r| r.owner == owner) {
                    self.record = None;
                }
            }
            Action::Set(argv) => {
                let cwd = fields
                    .cwd
                    .map(ResumeCwd::Explicit)
                    .or_else(|| info.cwd.map(ResumeCwd::Observed));
                self.record = Some(ResumeRecord { argv, cwd, owner });
            }
        }
    }
}

enum Action {
    Clear,
    Set(Vec<String>),
}

struct ParsedReport {
    action: Action,
    cwd: Option<String>,
}

fn split_trailing_mac(body: &[u8]) -> Option<(&[u8], &[u8])> {
    const MARKER: &[u8] = b":mac=";
    let pos = body
        .windows(MARKER.len())
        .rposition(|w| w == MARKER)?;
    let before = &body[..pos];
    let mac = &body[pos + MARKER.len()..];
    if mac.len() != 64 || !mac.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    Some((before, mac))
}

fn verify_mac(before_mac: &[u8], token: &[u8], mac_hex: &[u8]) -> bool {
    let mut hasher = Sha256::new();
    hasher.update(before_mac);
    hasher.update(b":");
    hasher.update(token);
    let digest = hasher.finalize();
    let expected = format!("{digest:x}");
    let expected = expected.as_bytes();
    if expected.len() != mac_hex.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in expected.iter().zip(mac_hex.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

fn is_pos_int(s: &[u8]) -> bool {
    !s.is_empty()
        && matches!(s[0], b'1'..=b'9')
        && s.iter().all(|b| b.is_ascii_digit())
}

fn extract_time(before_mac: &[u8]) -> Option<u64> {
    let mut found = None;
    for part in before_mac.split(|&b| b == b':') {
        if let Some(val) = part.strip_prefix(b"time=") {
            if found.is_some() || !is_pos_int(val) {
                return None;
            }
            found = Some(std::str::from_utf8(val).ok()?.parse::<u64>().ok()?);
        }
    }
    found
}

fn extract_pid(before_mac: &[u8]) -> Option<u32> {
    let mut found = None;
    for part in before_mac.split(|&b| b == b':') {
        if let Some(val) = part.strip_prefix(b"pid=") {
            if found.is_some() || !is_pos_int(val) {
                return None;
            }
            found = Some(std::str::from_utf8(val).ok()?.parse::<u32>().ok()?);
        }
    }
    found
}

fn parse_body(before_mac: &[u8]) -> Result<ParsedReport, ()> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut pid: Option<u32> = None;
    let mut argv_raw: Option<&str> = None;
    let mut cwd_raw: Option<&str> = None;
    let mut clear_raw: Option<&str> = None;
    let mut need_raw: Option<&str> = None;

    for part in before_mac.split(|&b| b == b':') {
        let eq = part.iter().position(|&b| b == b'=').ok_or(())?;
        let key_bytes = &part[..eq];
        let val_bytes = &part[eq + 1..];
        if key_bytes.is_empty() || !key_bytes.iter().all(|b| b.is_ascii_lowercase()) {
            return Err(());
        }
        if !val_bytes.iter().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b',' | b'+' | b'/' | b'=' | b'-')
        }) {
            return Err(());
        }
        let key = std::str::from_utf8(key_bytes).map_err(|_| ())?;
        let val = std::str::from_utf8(val_bytes).map_err(|_| ())?;
        if key == "mac" || !seen.insert(key) {
            return Err(());
        }
        match key {
            "pid" => {
                if !is_pos_int(val_bytes) {
                    return Err(());
                }
                pid = Some(val.parse::<u32>().map_err(|_| ())?);
            }
            "time" => {}
            "argv" => argv_raw = Some(val),
            "cwd" => cwd_raw = Some(val),
            "clear" => clear_raw = Some(val),
            "need" => need_raw = Some(val),
            _ => {}
        }
    }

    let _pid = pid.ok_or(())?;

    if let Some(need) = need_raw {
        for item in need.split(',') {
            if !matches!(
                item,
                "pid" | "time" | "mac" | "argv" | "cwd" | "clear" | "need"
            ) {
                return Err(());
            }
        }
    }

    let action = match (argv_raw, clear_raw) {
        (Some(raw), None) => Action::Set(decode_argv(raw)?),
        (None, Some("1")) => Action::Clear,
        _ => return Err(()),
    };

    let cwd = match cwd_raw {
        Some(raw) => {
            let decoded = decode_field(raw)?;
            if !decoded.starts_with('/') {
                return Err(());
            }
            Some(decoded)
        }
        None => None,
    };

    Ok(ParsedReport { action, cwd })
}

fn decode_field(raw: &str) -> Result<String, ()> {
    let bytes = if raw.ends_with('=') {
        STANDARD.decode(raw)
    } else {
        STANDARD_NO_PAD.decode(raw)
    }
    .map_err(|_| ())?;
    let s = String::from_utf8(bytes).map_err(|_| ())?;
    if s.chars()
        .any(|c| matches!(c, '\u{0000}'..='\u{001F}' | '\u{007F}'..='\u{009F}'))
    {
        return Err(());
    }
    Ok(s)
}

fn decode_argv(raw: &str) -> Result<Vec<String>, ()> {
    let parts: Vec<&str> = raw.split(',').collect();
    if parts.len() > MAX_ARGV_LEN {
        return Err(());
    }
    let mut argv = Vec::with_capacity(parts.len());
    for part in parts {
        argv.push(decode_field(part)?);
    }
    let cmd = &argv[0];
    if cmd.is_empty() || cmd == "." || cmd == ".." || cmd.starts_with('-') {
        return Err(());
    }
    let is_bare = !cmd.contains('/') && !cmd.contains('\\');
    let is_abs = cmd.starts_with('/');
    if !is_bare && !is_abs {
        return Err(());
    }
    Ok(argv)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const TOKEN: &str = "dummy-token-replace-me";
    const PTY: u64 = 0x8803;

    struct MockProbe {
        now: u64,
        uid: u32,
        procs: HashMap<u32, OwnerInfo>,
    }

    impl MockProbe {
        fn new(now: u64) -> Self {
            let mut procs = HashMap::new();
            procs.insert(
                100,
                OwnerInfo {
                    uid: 1000,
                    tty_nr: PTY,
                    start_time: 555,
                    cwd: Some("/home/user/proj".into()),
                },
            );
            Self {
                now,
                uid: 1000,
                procs,
            }
        }
    }

    impl ProcessProbe for MockProbe {
        fn now_secs(&self) -> u64 {
            self.now
        }
        fn effective_uid(&self) -> u32 {
            self.uid
        }
        fn owner_info(&self, pid: u32) -> Option<OwnerInfo> {
            self.procs.get(&pid).cloned()
        }
    }

    fn sign(body: &str, token: &str) -> Vec<u8> {
        let mut h = Sha256::new();
        h.update(body.as_bytes());
        h.update(b":");
        h.update(token.as_bytes());
        format!("{body}:mac={:x}", h.finalize()).into_bytes()
    }

    fn b64(s: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(s)
    }

    fn state() -> ProgramResumeState {
        let mut s = ProgramResumeState::new(Some(PTY));
        s.set_token(TOKEN.into());
        s
    }

    #[test]
    fn accept_set_update_and_clear() {
        let probe = MockProbe::new(1000);
        let mut st = state();

        let rep = sign(&format!("pid=100:time=1000:argv={},{}", b64("pi"), b64("--session")), TOKEN);
        st.handle_report_with(&rep, &probe);
        let rec = st.live_record_with(&probe).unwrap();
        assert_eq!(rec.argv, vec!["pi", "--session"]);
        assert_eq!(rec.cwd, Some(ResumeCwd::Observed("/home/user/proj".into())));

        // Same-second update with explicit cwd.
        let rep2 = sign(
            &format!("pid=100:time=1000:argv={}:cwd={}", b64("/usr/bin/nvim"), b64("/tmp")),
            TOKEN,
        );
        st.handle_report_with(&rep2, &probe);
        let rec = st.live_record_with(&probe).unwrap();
        assert_eq!(rec.argv, vec!["/usr/bin/nvim"]);
        assert_eq!(rec.cwd, Some(ResumeCwd::Explicit("/tmp".into())));

        // Clear by owner removes record.
        let clr = sign("pid=100:time=1001:clear=1", TOKEN);
        st.handle_report_with(&clr, &probe);
        assert!(st.live_record_with(&probe).is_none());

        // Replay of earlier time after clear is ignored.
        st.handle_report_with(&rep, &probe);
        assert!(st.live_record_with(&probe).is_none());
    }

    #[test]
    fn ignore_cases_preserve_existing_record() {
        let probe = MockProbe::new(1000);
        let mut st = state();
        let valid = sign(&format!("pid=100:time=1000:argv={}", b64("pi")), TOKEN);
        st.handle_report_with(&valid, &probe);

        // Query `?`, bad MAC, wrong token, missing MAC, out-of-window time, older time with invalid body.
        st.handle_report_with(b"?", &probe);
        st.handle_report_with(b"pid=100:time=1000:clear=1:mac=0000000000000000000000000000000000000000000000000000000000000000", &probe);
        st.handle_report_with(&sign("pid=100:time=1000:clear=1", "wrong-token"), &probe);
        st.handle_report_with(b"pid=100:time=1000:clear=1", &probe);
        st.handle_report_with(&sign("pid=100:time=1061:clear=1", TOKEN), &probe);
        st.handle_report_with(&sign("pid=100:time=999:argv=Li9iYWQ=", TOKEN), &probe);

        assert_eq!(st.live_record_with(&probe).unwrap().argv, vec!["pi"]);
    }

    #[test]
    fn reject_cases_clear_owners_record() {
        let probe = MockProbe::new(1000);
        let valid = sign(&format!("pid=100:time=1000:argv={}", b64("pi")), TOKEN);

        let bad_reports = [
            format!("pid=100:time=1000:argv={}", b64("./run.sh")),
            format!("pid=100:time=1000:argv={}", b64("-flag")),
            format!("pid=100:time=1000:argv={}", b64("..")),
            format!("pid=100:time=1000:argv={}:clear=1", b64("pi")),
            format!("pid=100:time=1000:argv={}:cwd={}", b64("pi"), b64("rel/path")),
            format!("pid=100:time=1000:argv={}:need=future", b64("pi")),
            format!("pid=100:time=1000:argv={}", b64("pi\n")),
            "pid=100:time=1000:clear=2".to_string(),
        ];

        for bad in bad_reports {
            let mut st = state();
            st.handle_report_with(&valid, &probe);
            st.handle_report_with(&sign(&bad, TOKEN), &probe);
            assert!(
                st.live_record_with(&probe).is_none(),
                "expected reject to clear record for: {}",
                bad
            );
        }
    }

    #[test]
    fn owner_validation_and_pid_reuse() {
        let mut probe = MockProbe::new(1000);
        probe.procs.insert(
            200,
            OwnerInfo {
                uid: 1000,
                tty_nr: PTY + 1,
                start_time: 777,
                cwd: None,
            },
        );
        probe.procs.insert(
            201,
            OwnerInfo {
                uid: 1000,
                tty_nr: PTY,
                start_time: 888,
                cwd: None,
            },
        );

        let mut st = state();
        // Wrong tty rejected.
        st.handle_report_with(&sign(&format!("pid=200:time=1000:argv={}", b64("pi")), TOKEN), &probe);
        assert!(st.live_record_with(&probe).is_none());

        // Valid owner 100 sets record; non-owner 201 clear does not remove it.
        st.handle_report_with(&sign(&format!("pid=100:time=1000:argv={}", b64("pi")), TOKEN), &probe);
        st.handle_report_with(&sign("pid=201:time=1000:clear=1", TOKEN), &probe);
        assert_eq!(st.live_record_with(&probe).unwrap().argv, vec!["pi"]);

        // PID reuse (different start_time) drops record on live_record check.
        probe.procs.get_mut(&100).unwrap().start_time = 999;
        assert!(st.live_record_with(&probe).is_none());
    }

    #[test]
    fn duplicate_keys_and_base64_padding() {
        let probe = MockProbe::new(1000);
        let mut st = state();
        let valid = sign(&format!("pid=100:time=1000:argv={}", b64("pi")), TOKEN);
        st.handle_report_with(&valid, &probe);

        // Duplicate time= is ignored and preserves the existing record.
        st.handle_report_with(
            &sign(&format!("pid=100:time=1000:time=500:argv={}", b64("./bad")), TOKEN),
            &probe,
        );
        assert_eq!(st.live_record_with(&probe).unwrap().argv, vec!["pi"]);

        // Duplicate pid= has no unambiguous owner and does not clear pid 100's record.
        st.handle_report_with(
            &sign(&format!("pid=100:pid=200:time=1000:argv={}", b64("nvim")), TOKEN),
            &probe,
        );
        assert_eq!(st.live_record_with(&probe).unwrap().argv, vec!["pi"]);

        // Unpadded base64 ("YQ" -> "a") is accepted.
        st.handle_report_with(&sign("pid=100:time=1000:argv=YQ", TOKEN), &probe);
        assert_eq!(st.live_record_with(&probe).unwrap().argv, vec!["a"]);

        // Incorrect partial padding ("YQ=") is rejected and clears owner's record.
        st.handle_report_with(&sign("pid=100:time=1000:argv=YQ=", TOKEN), &probe);
        assert!(st.live_record_with(&probe).is_none());
    }
}
