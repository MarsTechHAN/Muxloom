//! Agy profiles: more than one account on one machine.
//!
//! Antigravity keeps everything it knows about the person using it — the
//! sign-in, the settings, every conversation — under `~/.gemini`, and finds that
//! through `HOME`. A profile is therefore a home directory of its own that an
//! Agy session is started in. `default` is the user's real home and always
//! exists; every other profile lives under the daemon's state directory, in
//! `profiles/<name>`, and is made by the person asking for it.
//!
//! A home that held nothing but `.gemini` would cost everything else the agent
//! reaches through `HOME` — git's config, ssh keys, toolchains, the user's own
//! `~/.local/bin`. So a profile home mirrors the real one: every entry of the
//! real home is a symbolic link back to it, except `.gemini`, which is a real
//! folder whose shared parts (`config`, holding the MCP registration and the
//! skills) are links again and whose `antigravity-cli` — the account and its
//! conversations — belongs to the profile alone. The mirror is refreshed on
//! every launch, so something added to the real home later appears in each
//! profile too.
//!
//! Moving a conversation between profiles copies what `agy --resume` needs and
//! nothing else: the conversation store, its brain folder, its annotation, and
//! its lines in `history.jsonl`. Whichever profile holds the most recently
//! written copy is the one a resume brings it from, so switching back and forth
//! never resumes a stale copy.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// What a daemon that keeps profiles says it can do.
pub const CAPABILITY: &str = "profiles-v1";

/// What a daemon that can rename an existing profile says it can do.
pub const RENAME_CAPABILITY: &str = "profile-rename-v1";

/// What a daemon that supports viewer-driven `ListProfiles { refresh: true }`
/// says it can do.
pub const USAGE_REFRESH_CAPABILITY: &str = "profile-usage-refresh-v1";

/// What a daemon that tracks per-session `profile_auto` policy and propagates
/// `auto` load-balancing to subagents of an `auto` main agent says it can do.
pub const AUTO_SUBAGENTS_CAPABILITY: &str = "profile-auto-subagents-v1";

/// Effective quota pressure (in percentage points) attributed to each live Agy
/// session already running on a profile when ranking `auto` load-balance
/// candidates, so parallel subagent fan-out spreads across healthy accounts.
const LIVE_SESSION_QUOTA_WEIGHT: u8 = 4;

/// The name the user's own home goes by.
pub const DEFAULT_PROFILE: &str = "default";

/// Reserved profile selector meaning quota-aware automatic load balancing
/// across signed-in profiles. Only offered when at least two profiles are
/// signed in.
pub const AUTO_PROFILE: &str = "auto";

/// Where Agy keeps an account and its conversations, under a home.
const AGY_DATA: &str = "antigravity-cli";
/// Per-account unified session marker that Agy writes directly under `~/.gemini`.
const AGY_UNIFIED_SESSION_FILE: &str = "antigravity-unified-session";
/// Environment variable that tells Agy (`>= 1.6.1`) to bypass the OS keyring /
/// macOS login Keychain and store OAuth tokens in `$HOME/.gemini/antigravity-cli/`
/// instead. Must be set for every non-default profile so profiles do not share
/// a single system Keychain entry.
pub const AGY_FORCE_FILE_TOKEN_STORAGE_ENV: &str = "AGY_CLI_FORCE_FILE_TOKEN_STORAGE";
/// The legacy file a signed-in Agy keeps its credentials in; newer unified
/// logins write `antigravity-oauth-token-unified`.
#[cfg(test)]
const AGY_TOKEN: &str = "antigravity-oauth-token";
/// The file naming the profile new sessions start in.
const ACTIVE_FILE: &str = ".active";
/// Disk cache of recently probed `agy usage --json` snapshots.
const USAGE_CACHE_FILE: &str = ".usage-cache.json";
/// How long a cached quota snapshot is considered fresh before re-probing in
/// background calls.
pub const USAGE_CACHE_TTL_SECS: u64 = 180;
/// Short freshness window used when a person is actively viewing the profiles
/// panel so periodic refreshes show live consumption without hammering `agy`.
pub const USAGE_VIEW_REFRESH_TTL_SECS: u64 = 15;
/// Maximum wall-clock time to wait for a single `agy usage --json` probe.
#[cfg(not(test))]
const USAGE_PROBE_TIMEOUT_SECS: u64 = 6;

/// Whether a file-based Agy OAuth token exists under `home`.
///
/// Older Agy logins write `antigravity-oauth-token`, newer unified OAuth
/// logins write `antigravity-oauth-token-unified`, and standalone builds may
/// use `jetski-standalone-oauth-token*`. Companion empty marker files such as
/// `antigravity-oauth-token-unified-session` do not count as signed in.
fn has_file_token(home: &Path) -> bool {
    let data = home.join(".gemini").join(AGY_DATA);
    let Ok(entries) = fs::read_dir(&data) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let Ok(name) = entry.file_name().into_string() else {
            return false;
        };
        if !name.contains("-oauth-token") || name.ends_with("-session") {
            return false;
        }
        entry
            .metadata()
            .is_ok_and(|meta| meta.is_file() && meta.len() > 0)
    })
}

/// Whether the macOS login Keychain holds an Agy OAuth token for the user's
/// `default` profile. Queries metadata only (never `-w`) so it never prompts.
#[cfg(all(target_os = "macos", not(test)))]
fn has_macos_keychain_token() -> bool {
    use std::process::{Command, Stdio};

    ["antigravity-unified", "antigravity"]
        .into_iter()
        .any(|account| {
            Command::new("/usr/bin/security")
                .args(["find-generic-password", "-s", "gemini", "-a", account])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        })
}

#[cfg(not(all(target_os = "macos", not(test))))]
fn has_macos_keychain_token() -> bool {
    false
}

/// Whether an Agy account is signed in under `home`.
///
/// Non-default profiles always run with [`AGY_FORCE_FILE_TOKEN_STORAGE_ENV`],
/// so their credentials live exclusively on disk. The `default` profile may
/// also be signed in via the macOS login Keychain.
fn is_signed_in_for(home: &Path, is_default: bool) -> bool {
    has_file_token(home) || (is_default && has_macos_keychain_token())
}

#[cfg(test)]
fn is_signed_in(home: &Path) -> bool {
    is_signed_in_for(home, true)
}

/// Remaining quota for one Agy profile, probed from `agy usage --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ProfileUsage {
    /// Gemini weekly remaining percentage (`0..=100`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gemini_weekly_pct: Option<u8>,
    /// Gemini 5-hour rolling window remaining percentage (`0..=100`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gemini_5h_pct: Option<u8>,
    /// Claude / GPT (third-party) weekly remaining percentage (`0..=100`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub third_party_weekly_pct: Option<u8>,
    /// Claude / GPT (third-party) 5-hour window remaining percentage (`0..=100`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub third_party_5h_pct: Option<u8>,
    /// Earliest 5-hour rolling window reset timestamp (ISO-8601), if reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub five_hour_reset_time: Option<String>,
    /// Earliest weekly cycle reset timestamp (ISO-8601), if reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekly_reset_time: Option<String>,
    /// Earliest reset timestamp among active buckets (ISO-8601), if reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_time: Option<String>,
    /// Unix epoch seconds when this usage snapshot was collected.
    #[serde(default)]
    pub updated_at: u64,
}

impl ProfileUsage {
    fn all_buckets(&self) -> impl Iterator<Item = u8> {
        [
            self.gemini_5h_pct,
            self.gemini_weekly_pct,
            self.third_party_5h_pct,
            self.third_party_weekly_pct,
        ]
        .into_iter()
        .flatten()
    }

    /// The tightest remaining quota across all known buckets (`0..=100`).
    pub fn effective_remaining_pct(&self) -> Option<u8> {
        self.all_buckets().min()
    }

    /// Mean remaining quota across all known buckets (`0..=100`), used to break
    /// ties when two profiles share the same bottleneck percentage.
    pub fn average_remaining_pct(&self) -> Option<u8> {
        let mut sum: u32 = 0;
        let mut count: u32 = 0;
        for pct in self.all_buckets() {
            sum += u32::from(pct);
            count += 1;
        }
        (count > 0).then(|| (sum / count) as u8)
    }

    /// Tightest 5-hour rolling window remaining percentage (`0..=100`).
    pub fn five_hour_remaining_pct(&self) -> Option<u8> {
        [self.gemini_5h_pct, self.third_party_5h_pct]
            .into_iter()
            .flatten()
            .min()
    }

    /// Tightest weekly remaining percentage (`0..=100`).
    pub fn weekly_remaining_pct(&self) -> Option<u8> {
        [self.gemini_weekly_pct, self.third_party_weekly_pct]
            .into_iter()
            .flatten()
            .min()
    }

    /// Short human-readable summary for badges and picker rows.
    pub fn compact_summary(&self) -> Option<String> {
        match (self.five_hour_remaining_pct(), self.weekly_remaining_pct()) {
            (Some(h), Some(w)) if h == w => Some(format!("{h}%")),
            (Some(h), Some(w)) => Some(format!("{h}% 5h · {w}% wk")),
            (Some(h), None) => Some(format!("{h}% 5h")),
            (None, Some(w)) => Some(format!("{w}% wk")),
            (None, None) => None,
        }
    }

    /// Detailed summary including remaining time until the 5-hour window and
    /// weekly cycle resets, evaluated against the current wall-clock time.
    pub fn detailed_summary(&self) -> Option<String> {
        self.detailed_summary_at(current_unix_secs())
    }

    /// Detailed summary including remaining time until the 5-hour window and
    /// weekly cycle resets at `now_secs`.
    pub fn detailed_summary_at(&self, now_secs: u64) -> Option<String> {
        let h_cd = self
            .five_hour_reset_time
            .as_deref()
            .and_then(|ts| format_reset_countdown(ts, now_secs));
        let w_cd = self
            .weekly_reset_time
            .as_deref()
            .and_then(|ts| format_reset_countdown(ts, now_secs));
        let legacy_cd = (h_cd.is_none() && w_cd.is_none())
            .then(|| {
                self.reset_time
                    .as_deref()
                    .and_then(|ts| format_reset_countdown(ts, now_secs))
            })
            .flatten();

        let fmt_5h = |h: u8| match &h_cd {
            Some(cd) => format!("{h}% 5h ({cd})"),
            None => format!("{h}% 5h"),
        };
        let fmt_wk = |w: u8| match &w_cd {
            Some(cd) => format!("{w}% wk ({cd})"),
            None => format!("{w}% wk"),
        };

        let base = match (self.five_hour_remaining_pct(), self.weekly_remaining_pct()) {
            (Some(h), Some(w)) if h == w && h_cd.is_none() && w_cd.is_none() => {
                Some(format!("{h}%"))
            }
            (Some(h), Some(w)) => Some(format!("{} · {}", fmt_5h(h), fmt_wk(w))),
            (Some(h), None) => Some(fmt_5h(h)),
            (None, Some(w)) => Some(fmt_wk(w)),
            (None, None) => None,
        }?;
        Ok::<String, ()>(match legacy_cd {
            Some(cd) => format!("{base} ({cd})"),
            None => base,
        })
        .ok()
    }
}

/// Parse an ISO-8601 / RFC-3339 timestamp (such as `"2027-01-07T07:20:27Z"` or
/// `"2026-12-31T04:20:27-08:00"`) into Unix epoch seconds.
pub fn parse_iso8601_unix_secs(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.len() < 19 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' || !matches!(bytes[10], b'T' | b't' | b' ') {
        return None;
    }
    if bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: u32 = s[5..7].parse().ok()?;
    let day: u32 = s[8..10].parse().ok()?;
    let hour: i64 = s[11..13].parse().ok()?;
    let minute: i64 = s[14..16].parse().ok()?;
    let second: i64 = s[17..19].parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }
    let mut rest = &s[19..];
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits = after_dot.chars().take_while(char::is_ascii_digit).count();
        rest = &after_dot[digits..];
    }
    let tz_offset_secs: i64 = if rest.eq_ignore_ascii_case("Z") {
        0
    } else {
        let sign = rest.chars().next().filter(|c| matches!(c, '+' | '-'))?;
        let tz = &rest[1..];
        let (zh, zm): (i64, i64) = if let Some((h, m)) = tz.split_once(':') {
            (h.parse().ok()?, m.parse().ok()?)
        } else if tz.len() == 4 {
            (tz[0..2].parse().ok()?, tz[2..4].parse().ok()?)
        } else if tz.len() == 2 {
            (tz.parse().ok()?, 0)
        } else {
            return None;
        };
        if !(0..=23).contains(&zh) || !(0..=59).contains(&zm) {
            return None;
        }
        let abs = zh * 3600 + zm * 60;
        if sign == '+' { abs } else { -abs }
    };

    let days = days_from_civil(year, month, day);
    let utc_secs = days
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + minute * 60 + second.min(59))?
        .checked_sub(tz_offset_secs)?;
    u64::try_from(utc_secs).ok()
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u32;
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + i64::from(doe) - 719_468
}

/// Format remaining time from `now_secs` until an ISO-8601 `reset_iso`
/// timestamp as a compact string such as `"3h55m"` or `"6d22h"`.
pub fn format_reset_countdown(reset_iso: &str, now_secs: u64) -> Option<String> {
    let reset_secs = parse_iso8601_unix_secs(reset_iso)?;
    let remaining = reset_secs.saturating_sub(now_secs);
    Some(if remaining == 0 {
        "now".into()
    } else if remaining < 60 {
        "<1m".into()
    } else if remaining < 3600 {
        format!("{}m", remaining / 60)
    } else if remaining < 86_400 {
        let h = remaining / 3600;
        let m = (remaining % 3600) / 60;
        if m == 0 {
            format!("{h}h")
        } else {
            format!("{h}h{m}m")
        }
    } else {
        let d = remaining / 86_400;
        let h = (remaining % 86_400) / 3600;
        if h == 0 {
            format!("{d}d")
        } else {
            format!("{d}d{h}h")
        }
    })
}

fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Parse stdout of `agy usage --json` into a [`ProfileUsage`] snapshot.
pub fn parse_agy_usage_json(raw: &str, now_secs: u64) -> Option<ProfileUsage> {
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    if end < start {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(&raw[start..=end]).ok()?;
    if let Some(status) = value.get("status").and_then(serde_json::Value::as_str)
        && !status.eq_ignore_ascii_case("SUCCESS")
    {
        return None;
    }
    let groups = value
        .pointer("/command/data/groups")
        .or_else(|| value.pointer("/data/groups"))
        .or_else(|| value.get("groups"))
        .and_then(serde_json::Value::as_array)?;

    let mut usage = ProfileUsage {
        updated_at: now_secs,
        ..ProfileUsage::default()
    };
    let mut best_depleted_reset: Option<String> = None;
    let mut best_any_reset: Option<String> = None;
    let mut best_depleted_5h_reset: Option<String> = None;
    let mut best_any_5h_reset: Option<String> = None;
    let mut best_depleted_wk_reset: Option<String> = None;
    let mut best_any_wk_reset: Option<String> = None;

    for group in groups {
        let group_name = group
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        let Some(buckets) = group.get("buckets").and_then(serde_json::Value::as_array) else {
            continue;
        };
        for bucket in buckets {
            let Some(fraction) = bucket
                .get("remaining_fraction")
                .and_then(serde_json::Value::as_f64)
            else {
                continue;
            };
            if !fraction.is_finite() {
                continue;
            }
            let pct = (fraction.clamp(0.0, 1.0) * 100.0).round() as u8;
            let id = bucket
                .get("id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_ascii_lowercase();
            let window = bucket
                .get("window")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_ascii_lowercase();

            let is_3p = id.starts_with("3p")
                || group_name.contains("claude")
                || group_name.contains("gpt")
                || group_name.contains("3p")
                || group_name.contains("third");
            let is_gemini = !is_3p && (id.starts_with("gemini") || group_name.contains("gemini"));
            let is_5h = window.contains("5h") || window.contains("hour") || id.contains("5h");
            let is_weekly = window.contains("week") || id.contains("week");

            let slot = match (is_gemini, is_3p, is_5h, is_weekly) {
                (true, _, true, _) => Some(&mut usage.gemini_5h_pct),
                (true, _, _, true) => Some(&mut usage.gemini_weekly_pct),
                (_, true, true, _) => Some(&mut usage.third_party_5h_pct),
                (_, true, _, true) => Some(&mut usage.third_party_weekly_pct),
                (_, _, true, _) => Some(&mut usage.gemini_5h_pct),
                (_, _, _, true) => Some(&mut usage.gemini_weekly_pct),
                _ => None,
            };
            if let Some(target) = slot {
                *target = Some(target.map_or(pct, |existing| existing.min(pct)));
            }

            if let Some(reset) = bucket
                .get("reset_time")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let reset = reset.to_string();
                let pick_earlier = |slot: &mut Option<String>, candidate: &str| {
                    if slot
                        .as_ref()
                        .is_none_or(|current| candidate < current.as_str())
                    {
                        *slot = Some(candidate.to_string());
                    }
                };
                if pct < 100 {
                    pick_earlier(&mut best_depleted_reset, &reset);
                    if is_5h {
                        pick_earlier(&mut best_depleted_5h_reset, &reset);
                    }
                    if is_weekly {
                        pick_earlier(&mut best_depleted_wk_reset, &reset);
                    }
                }
                pick_earlier(&mut best_any_reset, &reset);
                if is_5h {
                    pick_earlier(&mut best_any_5h_reset, &reset);
                }
                if is_weekly {
                    pick_earlier(&mut best_any_wk_reset, &reset);
                }
            }
        }
    }

    usage.five_hour_reset_time = best_depleted_5h_reset.or(best_any_5h_reset);
    usage.weekly_reset_time = best_depleted_wk_reset.or(best_any_wk_reset);
    usage.reset_time = best_depleted_reset.or(best_any_reset);
    usage.effective_remaining_pct().map(|_| usage)
}

/// One profile, as a machine reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileInfo {
    /// `default` for the user's own home.
    pub name: String,
    /// Whether new Agy sessions on this machine start in it.
    /// When at least two profiles are signed in and every profile reports
    /// `active == false`, the machine default is `auto` (quota-aware load
    /// balancing).
    #[serde(default)]
    pub active: bool,
    /// Whether an Agy account is signed in there.
    #[serde(default)]
    pub signed_in: bool,
    /// Cached or freshly probed Agy quota usage, when signed in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<ProfileUsage>,
}

/// Whether `profile` asks for quota-aware automatic load balancing.
pub fn is_auto(profile: Option<&str>) -> bool {
    profile.is_some_and(|p| p.trim().eq_ignore_ascii_case(AUTO_PROFILE))
}

/// Whether quota-aware automatic load balancing is available for `profiles`.
/// Requires at least two signed-in profiles; otherwise `auto` is hidden.
pub fn can_load_balance(profiles: &[ProfileInfo]) -> bool {
    profiles.iter().filter(|p| p.signed_in).count() >= 2
}

/// Whether the machine's default profile is currently `auto` (quota-aware load
/// balancing).
pub fn machine_active_is_auto(profiles: &[ProfileInfo]) -> bool {
    can_load_balance(profiles) && profiles.iter().all(|p| !p.active)
}

/// The best concrete signed-in profile to launch into under quota-aware load
/// balancing. Prefers non-exhausted accounts, highest bottleneck remaining
/// quota, highest average quota, fewest live Agy sessions, active profile, and
/// alphabetical order.
pub fn recommended_load_balance<'a>(
    profiles: &'a [ProfileInfo],
    live_counts: &HashMap<String, usize>,
) -> Option<&'a ProfileInfo> {
    let rank = |p: &'a ProfileInfo| {
        let eff = p
            .usage
            .as_ref()
            .and_then(ProfileUsage::effective_remaining_pct);
        let not_exhausted = eff != Some(0);
        let eff_score = eff.unwrap_or(50);
        let avg_score = p
            .usage
            .as_ref()
            .and_then(ProfileUsage::average_remaining_pct)
            .unwrap_or(50);
        let live = live_counts.get(&p.name).copied().unwrap_or(0);
        let penalty = (live.min(12) as u8).saturating_mul(LIVE_SESSION_QUOTA_WEIGHT);
        let eff_adjusted = eff_score.saturating_sub(penalty);
        let avg_adjusted = avg_score.saturating_sub(penalty);
        (
            not_exhausted,
            eff_adjusted,
            avg_adjusted,
            std::cmp::Reverse(live),
            eff_score,
            avg_score,
            p.active,
            std::cmp::Reverse(p.name.as_str()),
        )
    };
    profiles
        .iter()
        .filter(|p| p.signed_in)
        .max_by(|a, b| rank(a).cmp(&rank(b)))
}

/// Choose a concrete profile name under quota-aware load balancing.
pub fn pick_load_balanced(
    profiles: &[ProfileInfo],
    live_counts: &HashMap<String, usize>,
) -> Option<String> {
    recommended_load_balance(profiles, live_counts).map(|p| p.name.clone())
}

/// `None` for the user's own home, the profile's name otherwise. Blank and
/// `default` both mean the user's own home.
pub fn normalize(profile: Option<&str>) -> Option<String> {
    let profile = profile?.trim();
    (!profile.is_empty() && profile != DEFAULT_PROFILE).then(|| profile.to_string())
}

/// What a profile is shown as: its name, `default` for the user's own home.
pub fn display(profile: Option<&str>) -> &str {
    match profile {
        Some(name) if !name.trim().is_empty() => name,
        _ => DEFAULT_PROFILE,
    }
}

/// A name a profile may be created under: lowercase letters, digits, `-` and
/// `_`, starting with a letter or digit, at most 32 characters, and not a
/// reserved name (`default`, `auto`).
pub fn validate_name(name: &str) -> Result<()> {
    if name == DEFAULT_PROFILE {
        bail!("`default` is the user's own home and cannot be created");
    }
    if name == AUTO_PROFILE {
        bail!("`auto` is reserved for quota-aware load balancing and cannot be created");
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        bail!("a profile needs a name");
    };
    if name.len() > 32 {
        bail!("profile name {name:?} is longer than 32 characters");
    }
    let allowed = |char: char| char.is_ascii_lowercase() || char.is_ascii_digit();
    if !allowed(first) || !chars.all(|char| allowed(char) || char == '-' || char == '_') {
        bail!(
            "profile name {name:?} may use only lowercase letters, digits, `-` and `_`, \
             starting with a letter or digit"
        );
    }
    Ok(())
}

/// A conversation id safe to use as a file name.
fn validate_conversation(id: &str) -> Result<()> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .chars()
            .all(|char| char.is_ascii_alphanumeric() || char == '-' || char == '_')
    {
        bail!("{id:?} is not a conversation id");
    }
    Ok(())
}

/// The profiles of one machine.
#[derive(Debug, Clone)]
pub struct ProfileStore {
    root: PathBuf,
    real_home: PathBuf,
}

/// Where the serving daemon keeps its profiles, once it has said so. Readers of
/// Agy's history that run outside a daemon — and every test that does not set
/// one up — see only the user's own home.
static INSTALLED: RwLock<Option<PathBuf>> = RwLock::new(None);

/// Tell this process where the machine's profiles live. Called once by a daemon
/// as it starts serving its state directory.
pub fn install(root: PathBuf) {
    *INSTALLED
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(root);
}

impl ProfileStore {
    pub fn new(root: PathBuf, real_home: PathBuf) -> Self {
        Self { root, real_home }
    }

    /// The store this process was told about with [`install`], over the user's
    /// own home.
    pub fn installed() -> Option<Self> {
        let root = INSTALLED
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()?;
        Some(Self::new(root, crate::config::home_dir_option()?))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn real_home(&self) -> &Path {
        &self.real_home
    }

    /// The profiles made on this machine, by name, not counting `default`.
    pub fn names(&self) -> Vec<String> {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .flatten()
            .filter(|entry| entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false))
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| validate_name(name).is_ok())
            .collect();
        names.sort();
        names
    }

    pub fn exists(&self, profile: Option<&str>) -> bool {
        match normalize(profile) {
            None => true,
            Some(name) => validate_name(&name).is_ok() && self.root.join(&name).is_dir(),
        }
    }

    /// Every profile, `default` first, annotated with cached quota usage.
    pub fn list(&self) -> Vec<ProfileInfo> {
        let cache = self.load_usage_cache();
        self.build_list(&cache)
    }

    /// Every profile, `default` first, probing `agy usage --json` in parallel
    /// for signed-in profiles whose cached usage is missing or stale.
    pub fn list_with_usage(
        &self,
        agy_cmd: Option<&str>,
        env: &[(String, String)],
        refresh_stale: bool,
    ) -> Vec<ProfileInfo> {
        self.list_with_usage_ttl(agy_cmd, env, refresh_stale, USAGE_CACHE_TTL_SECS)
    }

    /// Like [`Self::list_with_usage`], using a caller-chosen cache freshness
    /// window `ttl_secs` (e.g. [`USAGE_VIEW_REFRESH_TTL_SECS`] while the user
    /// is actively watching the profiles panel).
    pub fn list_with_usage_ttl(
        &self,
        agy_cmd: Option<&str>,
        env: &[(String, String)],
        refresh_stale: bool,
        ttl_secs: u64,
    ) -> Vec<ProfileInfo> {
        #[allow(unused_mut)]
        let mut cache = self.load_usage_cache();
        #[cfg(not(test))]
        if refresh_stale {
            let now = current_unix_secs();
            let stale: Vec<(Option<String>, String, PathBuf)> = std::iter::once(None)
                .chain(self.names().into_iter().map(Some))
                .filter_map(|opt_name| {
                    let home = self.home_path(opt_name.as_deref());
                    if !is_signed_in_for(&home, opt_name.is_none()) {
                        return None;
                    }
                    let key = display(opt_name.as_deref()).to_string();
                    let fresh = cache
                        .get(&key)
                        .is_some_and(|u| now.saturating_sub(u.updated_at) < ttl_secs);
                    (!fresh).then_some((opt_name, key, home))
                })
                .collect();
            if !stale.is_empty()
                && let Some(binary) = resolve_agy_binary(agy_cmd, &self.real_home, env)
            {
                let results: Vec<(String, Option<ProfileUsage>)> = std::thread::scope(|scope| {
                    let handles: Vec<_> = stale
                        .into_iter()
                        .map(|(opt_name, key, home)| {
                            let bin = binary.clone();
                            scope.spawn(move || {
                                let usage =
                                    probe_profile_usage(&bin, &home, opt_name.is_some(), env, now);
                                (key, usage)
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .filter_map(|handle| handle.join().ok())
                        .collect()
                });
                let mut changed = false;
                for (key, usage) in results {
                    if let Some(usage) = usage {
                        cache.insert(key, usage);
                        changed = true;
                    }
                }
                if changed {
                    self.save_usage_cache(&cache);
                }
            }
        }
        #[cfg(test)]
        let _ = (agy_cmd, env, refresh_stale, ttl_secs);
        self.build_list(&cache)
    }

    fn build_list(&self, cache: &HashMap<String, ProfileUsage>) -> Vec<ProfileInfo> {
        let raw: Vec<(Option<String>, bool)> = std::iter::once(None)
            .chain(self.names().into_iter().map(Some))
            .map(|name| {
                let home = self.home_path(name.as_deref());
                let is_default = name.is_none();
                (name, is_signed_in_for(&home, is_default))
            })
            .collect();
        let signed_in_count = raw.iter().filter(|(_, signed)| *signed).count();
        let auto_active = self.active_is_auto() && signed_in_count >= 2;
        let concrete_active = if auto_active { None } else { self.active() };
        raw.into_iter()
            .map(|(name, signed_in)| {
                let display_name = display(name.as_deref()).to_string();
                let active = !auto_active && concrete_active == name;
                let usage = signed_in
                    .then(|| cache.get(&display_name).cloned())
                    .flatten();
                ProfileInfo {
                    name: display_name,
                    active,
                    signed_in,
                    usage,
                }
            })
            .collect()
    }

    fn signed_in_count(&self) -> usize {
        std::iter::once(None)
            .chain(self.names().into_iter().map(Some))
            .filter(|name| is_signed_in_for(&self.home_path(name.as_deref()), name.is_none()))
            .count()
    }

    fn load_usage_cache(&self) -> HashMap<String, ProfileUsage> {
        #[derive(Deserialize)]
        struct CacheFile {
            #[serde(default)]
            entries: HashMap<String, ProfileUsage>,
        }
        let Ok(raw) = fs::read_to_string(self.root.join(USAGE_CACHE_FILE)) else {
            return HashMap::new();
        };
        serde_json::from_str::<CacheFile>(&raw)
            .map(|file| file.entries)
            .unwrap_or_default()
    }

    /// Persist a usage cache map to disk. Also used by tests to seed quota
    /// snapshots without spawning external processes.
    pub fn save_usage_cache(&self, entries: &HashMap<String, ProfileUsage>) {
        #[derive(Serialize)]
        struct CacheFile<'a> {
            entries: &'a HashMap<String, ProfileUsage>,
        }
        if fs::create_dir_all(&self.root).is_err() {
            return;
        }
        if let Ok(bytes) = serde_json::to_vec(&CacheFile { entries }) {
            let _ = write_atomically(&self.root.join(USAGE_CACHE_FILE), &bytes);
        }
    }

    /// Record in the local usage cache that `profile` just hit a quota limit,
    /// so subsequent `auto` picks and subagent launches steer away from it
    /// until a later probe observes recovered quota.
    pub fn mark_profile_exhausted(&self, profile: Option<&str>, now_secs: u64) {
        let key = display(profile).to_string();
        let mut cache = self.load_usage_cache();
        let entry = cache.entry(key).or_default();
        if entry.effective_remaining_pct() != Some(0) {
            let mut clamped_any = false;
            for slot in [
                &mut entry.gemini_5h_pct,
                &mut entry.gemini_weekly_pct,
                &mut entry.third_party_5h_pct,
                &mut entry.third_party_weekly_pct,
            ] {
                if let Some(pct) = slot
                    && *pct <= 5
                {
                    *pct = 0;
                    clamped_any = true;
                }
            }
            if !clamped_any {
                entry.gemini_5h_pct = Some(0);
            }
            entry.updated_at = now_secs;
            self.save_usage_cache(&cache);
        }
    }

    /// Where a profile's home is, whether or not it has been made.
    fn home_path(&self, profile: Option<&str>) -> PathBuf {
        match normalize(profile) {
            None => self.real_home.clone(),
            Some(name) => self.root.join(name),
        }
    }

    /// The home of a profile that exists.
    pub fn home(&self, profile: Option<&str>) -> Result<PathBuf> {
        let Some(name) = normalize(profile) else {
            return Ok(self.real_home.clone());
        };
        validate_name(&name)?;
        let home = self.root.join(&name);
        if !home.is_dir() {
            bail!("no profile named {name:?} on this machine");
        }
        Ok(home)
    }

    /// Every profile's home, `default` first.
    pub fn homes(&self) -> Vec<(Option<String>, PathBuf)> {
        std::iter::once((None, self.real_home.clone()))
            .chain(
                self.names()
                    .into_iter()
                    .map(|name| (Some(name.clone()), self.root.join(name))),
            )
            .collect()
    }

    /// Which profile a file under one of the homes belongs to. A path inside a
    /// profile is checked before the real home, which contains them all.
    pub fn profile_of(&self, path: &Path) -> Option<String> {
        let relative = path.strip_prefix(&self.root).ok()?;
        let name = relative.components().next()?.as_os_str().to_str()?;
        validate_name(name).ok()?;
        Some(name.to_string())
    }

    fn active_raw(&self) -> Option<String> {
        let text = fs::read_to_string(self.root.join(ACTIVE_FILE)).ok()?;
        let trimmed = text.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }

    /// Whether the machine default is set to `auto` (quota-aware load balancing).
    pub fn active_is_auto(&self) -> bool {
        self.active_raw()
            .is_some_and(|name| name.eq_ignore_ascii_case(AUTO_PROFILE))
    }

    /// The concrete profile new sessions start in; `None` for `default` (or
    /// when `active_is_auto()` is enabled).
    pub fn active(&self) -> Option<String> {
        let name = self.active_raw()?;
        if name.eq_ignore_ascii_case(AUTO_PROFILE) {
            return None;
        }
        let name = normalize(Some(&name))?;
        self.exists(Some(&name)).then_some(name)
    }

    pub fn set_active(&self, profile: Option<&str>) -> Result<()> {
        let path = self.root.join(ACTIVE_FILE);
        if is_auto(profile) {
            if self.signed_in_count() < 2 {
                bail!("auto load-balance requires at least two signed-in profiles");
            }
            fs::create_dir_all(&self.root)?;
            return write_atomically(&path, AUTO_PROFILE.as_bytes());
        }
        let profile = normalize(profile);
        if let Some(name) = &profile {
            self.home(Some(name))?;
        }
        match profile {
            None => match fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error).with_context(|| format!("remove {}", path.display())),
            },
            Some(name) => {
                fs::create_dir_all(&self.root)?;
                write_atomically(&path, name.as_bytes())
            }
        }
    }

    /// Make a profile and lay out its home.
    pub fn create(&self, name: &str) -> Result<PathBuf> {
        validate_name(name)?;
        let home = self.root.join(name);
        if home.exists() {
            bail!("profile {name:?} already exists");
        }
        fs::create_dir_all(&home).with_context(|| format!("create {}", home.display()))?;
        self.prepare(Some(name))
    }

    /// Rename an existing non-default profile in place, preserving its account,
    /// conversations, active status, and cached quota snapshot.
    pub fn rename(&self, from: &str, to: &str) -> Result<()> {
        if from == DEFAULT_PROFILE {
            bail!("the default profile is your own home and cannot be renamed");
        }
        if is_auto(Some(from)) {
            bail!("`auto` is reserved for quota-aware load balancing and cannot be renamed");
        }
        let from_home = self.home(Some(from))?;
        validate_name(to)?;
        if from == to {
            return Ok(());
        }
        let to_home = self.root.join(to);
        if to_home.exists() {
            bail!("profile {to:?} already exists");
        }
        let was_active = self.active().as_deref() == Some(from);
        fs::rename(&from_home, &to_home)
            .with_context(|| format!("rename {} to {}", from_home.display(), to_home.display()))?;
        let _ = self.prepare(Some(to));
        if was_active {
            self.set_active(Some(to))?;
        }
        let mut cache = self.load_usage_cache();
        if let Some(usage) = cache.remove(from) {
            cache.insert(to.to_string(), usage);
            self.save_usage_cache(&cache);
        }
        Ok(())
    }

    /// Remove a profile and everything only it held: its account and its
    /// conversations. The links back into the real home are removed as links;
    /// nothing they point at is touched.
    pub fn delete(&self, name: &str) -> Result<()> {
        validate_name(name)?;
        let home = self.home(Some(name))?;
        if self.active().as_deref() == Some(name) {
            self.set_active(None)?;
        }
        // `remove_dir_all` unlinks symbolic links rather than following them,
        // which is what keeps the real home out of reach here.
        fs::remove_dir_all(&home).with_context(|| format!("remove {}", home.display()))?;
        if self.active_is_auto() && self.signed_in_count() < 2 {
            self.set_active(None)?;
        }
        Ok(())
    }

    /// Bring a profile's home up to date with the real one and return it. The
    /// user's own home needs nothing and is returned as it is.
    pub fn prepare(&self, profile: Option<&str>) -> Result<PathBuf> {
        let home = self.home(profile)?;
        if normalize(profile).is_none() {
            return Ok(home);
        }
        mirror(&self.real_home, &home, &[".gemini"])?;
        let real_gemini = self.real_home.join(".gemini");
        // The shared configuration has to exist to be shared: an MCP entry a
        // daemon writes there later must reach every profile, not only the
        // home it happened to be written in.
        fs::create_dir_all(real_gemini.join("config"))
            .with_context(|| format!("create {}", real_gemini.join("config").display()))?;
        let gemini = home.join(".gemini");
        ensure_real_dir(&gemini)?;
        mirror(&real_gemini, &gemini, &[AGY_DATA, AGY_UNIFIED_SESSION_FILE])?;
        let unified_session = gemini.join(AGY_UNIFIED_SESSION_FILE);
        if fs::symlink_metadata(&unified_session).is_ok_and(|meta| meta.file_type().is_symlink()) {
            let _ = fs::remove_file(&unified_session);
        }
        let data = gemini.join(AGY_DATA);
        ensure_real_dir(&data)?;
        // A new account starts with the user's preferences — model, trusted
        // folders, permissions — but never with their credentials.
        let settings = data.join("settings.json");
        let real_settings = real_gemini.join(AGY_DATA).join("settings.json");
        if !settings.exists() && real_settings.is_file() {
            fs::copy(&real_settings, &settings)
                .with_context(|| format!("copy {}", real_settings.display()))?;
        }
        Ok(home)
    }

    /// Make sure the newest copy of conversation `id` is the one `to` holds,
    /// copying it there from whichever profile wrote to it last. Returns the
    /// profile it was copied from (`Some(None)` for `default`), or `None` when
    /// nothing had to move.
    pub fn bring_conversation(&self, id: &str, to: Option<&str>) -> Result<Option<Option<String>>> {
        validate_conversation(id)?;
        let target = self.home(to)?;
        let target_stamp = conversation_stamp(&target, id);
        let newest = self
            .homes()
            .into_iter()
            .filter(|(_, home)| *home != target)
            .filter_map(|(name, home)| Some((conversation_stamp(&home, id)?, name, home)))
            .max_by_key(|(stamp, _, _)| *stamp);
        let Some((stamp, name, source)) = newest else {
            return Ok(None);
        };
        if target_stamp.is_some_and(|held| held >= stamp) {
            return Ok(None);
        }
        copy_conversation(id, &source, &target)?;
        Ok(Some(name))
    }
}

/// When the copy of conversation `id` under `home` was last written, or `None`
/// when that home holds none.
pub fn conversation_stamp(home: &Path, id: &str) -> Option<SystemTime> {
    let data = home.join(".gemini").join(AGY_DATA);
    let store = data.join("conversations");
    let brain = data.join("brain").join(id);
    [
        store.join(format!("{id}.db")),
        store.join(format!("{id}.db-wal")),
        brain
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl"),
        brain,
    ]
    .iter()
    .filter_map(|path| fs::metadata(path).ok()?.modified().ok())
    .max()
}

/// Copy everything `agy --resume <id>` reads from one home into another,
/// replacing whatever older copy the other held. Only ever called with the
/// conversation closed: the store is a SQLite file with a write-ahead log, and
/// the three files are copied as one set.
pub fn copy_conversation(id: &str, from: &Path, to: &Path) -> Result<()> {
    validate_conversation(id)?;
    let source = from.join(".gemini").join(AGY_DATA);
    let target = to.join(".gemini").join(AGY_DATA);
    if !source.is_dir() {
        bail!("{} holds no Antigravity data", from.display());
    }
    fs::create_dir_all(&target).with_context(|| format!("create {}", target.display()))?;

    let store = target.join("conversations");
    fs::create_dir_all(&store)?;
    for suffix in ["", "-wal", "-shm"] {
        let name = format!("{id}.db{suffix}");
        let from = source.join("conversations").join(&name);
        let to = store.join(&name);
        if from.is_file() {
            copy_file(&from, &to)?;
        } else if to.exists() {
            // A log left over from an older copy would be replayed over the
            // new store and corrupt it.
            fs::remove_file(&to).with_context(|| format!("remove {}", to.display()))?;
        }
    }

    let brain = source.join("brain").join(id);
    if brain.is_dir() {
        let parent = target.join("brain");
        fs::create_dir_all(&parent)?;
        let staging = parent.join(format!(".{id}.muxloom-copy"));
        if staging.exists() {
            fs::remove_dir_all(&staging)?;
        }
        copy_tree(&brain, &staging)?;
        let destination = parent.join(id);
        if destination.exists() {
            fs::remove_dir_all(&destination)
                .with_context(|| format!("remove {}", destination.display()))?;
        }
        fs::rename(&staging, &destination)
            .with_context(|| format!("move {} into place", destination.display()))?;
    }

    let annotation = source.join("annotations").join(format!("{id}.pbtxt"));
    if annotation.is_file() {
        let parent = target.join("annotations");
        fs::create_dir_all(&parent)?;
        copy_file(&annotation, &parent.join(format!("{id}.pbtxt")))?;
    }

    merge_history(
        id,
        &source.join("history.jsonl"),
        &target.join("history.jsonl"),
    )
}

/// Append to `to` the lines of `from` that belong to conversation `id` and
/// that `to` does not already hold.
fn merge_history(id: &str, from: &Path, to: &Path) -> Result<()> {
    let Ok(text) = fs::read_to_string(from) else {
        return Ok(());
    };
    let held: HashSet<String> = fs::read_to_string(to)
        .map(|text| text.lines().map(str::to_string).collect())
        .unwrap_or_default();
    let mut missing = String::new();
    for line in text.lines() {
        let belongs = serde_json::from_str::<serde_json::Value>(line)
            .ok()
            .and_then(|value| {
                value
                    .get("conversationId")
                    .and_then(serde_json::Value::as_str)
                    .map(|conversation| conversation == id)
            })
            .unwrap_or(false);
        if belongs && !held.contains(line) {
            missing.push_str(line);
            missing.push('\n');
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    // A file that does not end its last line would run the first appended
    // line into it.
    let needs_newline = fs::read(to)
        .map(|bytes| bytes.last().is_some_and(|last| *last != b'\n'))
        .unwrap_or(false);
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(to)
        .with_context(|| format!("open {}", to.display()))?;
    if needs_newline {
        file.write_all(b"\n")?;
    }
    file.write_all(missing.as_bytes())?;
    Ok(())
}

fn copy_file(from: &Path, to: &Path) -> Result<()> {
    if fs::symlink_metadata(to).is_ok_and(|meta| meta.file_type().is_symlink()) {
        fs::remove_file(to)?;
    }
    fs::copy(from, to).with_context(|| format!("copy {} to {}", from.display(), to.display()))?;
    Ok(())
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to).with_context(|| format!("create {}", to.display()))?;
    for entry in fs::read_dir(from).with_context(|| format!("read {}", from.display()))? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if kind.is_symlink() {
            link(&fs::read_link(entry.path())?, &target)?;
        } else {
            fs::copy(entry.path(), &target)
                .with_context(|| format!("copy {}", entry.path().display()))?;
        }
    }
    Ok(())
}

/// Give `mirror` a link to every entry of `real` it does not have, except the
/// names in `own`; drop links into `real` whose target has gone.
fn mirror(real: &Path, mirror: &Path, own: &[&str]) -> Result<()> {
    if let Ok(entries) = fs::read_dir(real) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if own.iter().any(|own| name == **own) {
                continue;
            }
            let path = mirror.join(&name);
            if fs::symlink_metadata(&path).is_err() {
                link(&entry.path(), &path)?;
            }
        }
    }
    if let Ok(entries) = fs::read_dir(mirror) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink()
                && fs::read_link(&path).is_ok_and(|target| target.starts_with(real))
                && !path.exists()
            {
                let _ = fs::remove_file(&path);
            }
        }
    }
    Ok(())
}

/// Make `path` a real directory. A link there — the mirror made before this
/// folder was the profile's own — is replaced by one.
fn ensure_real_dir(path: &Path) -> Result<()> {
    if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        fs::remove_file(path)?;
    }
    fs::create_dir_all(path).with_context(|| format!("create {}", path.display()))
}

#[cfg(unix)]
fn link(target: &Path, path: &Path) -> Result<()> {
    std::os::unix::fs::symlink(target, path)
        .with_context(|| format!("link {} to {}", path.display(), target.display()))
}

#[cfg(not(unix))]
fn link(_target: &Path, _path: &Path) -> Result<()> {
    bail!("profiles need symbolic links, which this platform does not offer")
}

fn write_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    let staging = path.with_extension("muxloom-tmp");
    fs::write(&staging, bytes).with_context(|| format!("write {}", staging.display()))?;
    fs::rename(&staging, path).with_context(|| format!("write {}", path.display()))
}

#[cfg(not(test))]
fn resolve_agy_binary(
    agy_cmd: Option<&str>,
    real_home: &Path,
    env: &[(String, String)],
) -> Option<PathBuf> {
    let search_path = env
        .iter()
        .rev()
        .find(|(k, _)| k == "PATH")
        .map(|(_, v)| std::ffi::OsString::from(v))
        .or_else(|| std::env::var_os("PATH"));

    let find_on_path = |name: &str| -> Option<PathBuf> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return None;
        }
        let candidate = PathBuf::from(trimmed);
        if candidate.is_absolute() || trimmed.contains(std::path::MAIN_SEPARATOR) {
            return candidate.is_file().then_some(candidate);
        }
        if let Some(paths) = search_path.as_deref() {
            for dir in std::env::split_paths(paths) {
                let full = dir.join(trimmed);
                if full.is_file() {
                    return Some(full);
                }
            }
        }
        None
    };

    if let Some(cmd) = agy_cmd
        && let Some(found) = find_on_path(cmd)
    {
        return Some(found);
    }
    if let Some(found) = find_on_path("agy") {
        return Some(found);
    }
    [
        real_home.join(".local/bin/agy"),
        real_home.join(".local/share/antigravity/bin/agy"),
    ]
    .into_iter()
    .find(|candidate| candidate.is_file())
}

#[cfg(not(test))]
fn probe_profile_usage(
    binary: &Path,
    home: &Path,
    override_home: bool,
    env: &[(String, String)],
    now_secs: u64,
) -> Option<ProfileUsage> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let mut command = Command::new(binary);
    command
        .args(["usage", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for (k, v) in env {
        if override_home && (k == "HOME" || k == AGY_FORCE_FILE_TOKEN_STORAGE_ENV) {
            continue;
        }
        command.env(k, v);
    }
    if override_home {
        command.env("HOME", home);
        command.env(AGY_FORCE_FILE_TOKEN_STORAGE_ENV, "1");
    }
    let mut child = command.spawn().ok()?;
    let stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = String::new();
        let mut out = stdout;
        let _ = out.read_to_string(&mut buf);
        buf
    });
    let deadline = Instant::now() + Duration::from_secs(USAGE_PROBE_TIMEOUT_SECS);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let output = reader.join().ok()?;
    if status.is_none_or(|s| !s.success()) {
        return None;
    }
    parse_agy_usage_json(&output, now_secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "muxloom-profiles-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        root
    }

    // Profiles are made of symbolic links, which only unix offers here.
    #[cfg(unix)]
    fn store(label: &str) -> (PathBuf, ProfileStore) {
        let base = scratch(label);
        let home = base.join("home");
        fs::create_dir_all(home.join(".gemini/antigravity-cli")).unwrap();
        fs::create_dir_all(home.join(".gemini/config")).unwrap();
        fs::create_dir_all(home.join(".ssh")).unwrap();
        fs::write(home.join(".gitconfig"), "[user]\n").unwrap();
        fs::write(
            home.join(".gemini/antigravity-cli/settings.json"),
            "{\"model\":\"x\"}",
        )
        .unwrap();
        fs::write(
            home.join(".gemini/antigravity-cli/antigravity-oauth-token"),
            "secret",
        )
        .unwrap();
        let store = ProfileStore::new(base.join("state/profiles"), home);
        (base, store)
    }

    // Profiles are made of symbolic links, which only unix offers here.
    #[cfg(unix)]
    fn write_conversation(home: &Path, id: &str, body: &str) {
        let data = home.join(".gemini/antigravity-cli");
        fs::create_dir_all(data.join("conversations")).unwrap();
        fs::create_dir_all(data.join(format!("brain/{id}/.system_generated/logs"))).unwrap();
        fs::create_dir_all(data.join("annotations")).unwrap();
        fs::write(data.join(format!("conversations/{id}.db")), body).unwrap();
        fs::write(
            data.join(format!(
                "brain/{id}/.system_generated/logs/transcript.jsonl"
            )),
            body,
        )
        .unwrap();
        fs::write(data.join(format!("annotations/{id}.pbtxt")), body).unwrap();
        let mut history = OpenOptions::new()
            .create(true)
            .append(true)
            .open(data.join("history.jsonl"))
            .unwrap();
        writeln!(
            history,
            "{{\"display\":\"{body}\",\"conversationId\":\"{id}\",\"workspace\":\"/work\"}}"
        )
        .unwrap();
    }

    #[test]
    fn names_are_validated() {
        assert!(validate_name("work").is_ok());
        assert!(validate_name("a-1_b").is_ok());
        assert!(validate_name("default").is_err());
        assert!(validate_name("auto").is_err());
        assert!(is_auto(Some("auto")));
        assert!(is_auto(Some(" AUTO ")));
        assert!(!is_auto(Some("default")));
        assert!(!is_auto(None));
        assert!(validate_name("").is_err());
        assert!(validate_name("Work").is_err());
        assert!(validate_name("../x").is_err());
        assert!(validate_name("-x").is_err());
        assert_eq!(normalize(Some("default")), None);
        assert_eq!(normalize(Some(" ")), None);
        assert_eq!(normalize(Some("work")).as_deref(), Some("work"));
    }

    #[test]
    fn signed_in_recognises_legacy_and_unified_tokens_and_ignores_session_markers() {
        let base = scratch("tokens");
        let data = base.join(".gemini/antigravity-cli");
        fs::create_dir_all(&data).unwrap();
        assert!(!is_signed_in(&base));

        // Empty session marker alone is not a sign-in.
        fs::write(data.join("antigravity-oauth-token-unified-session"), "").unwrap();
        assert!(!is_signed_in(&base));

        // Non-empty unified token counts as signed in.
        fs::write(data.join("antigravity-oauth-token-unified"), "token-bytes").unwrap();
        assert!(is_signed_in(&base));

        // Removing the unified token leaves only the session marker -> not signed in.
        fs::remove_file(data.join("antigravity-oauth-token-unified")).unwrap();
        assert!(!is_signed_in(&base));

        // Legacy token still counts, unless empty.
        fs::write(data.join(AGY_TOKEN), "").unwrap();
        assert!(!is_signed_in(&base));
        fs::write(data.join(AGY_TOKEN), "legacy-token").unwrap();
        assert!(is_signed_in(&base));

        fs::remove_dir_all(base).unwrap();
    }

    // Profiles are made of symbolic links, which only unix offers here.
    #[cfg(unix)]
    #[test]
    fn a_new_profile_mirrors_the_home_but_keeps_its_own_account() {
        let (base, store) = store("mirror");
        let home = store.create("work").unwrap();
        assert!(
            fs::symlink_metadata(home.join(".gitconfig"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            fs::symlink_metadata(home.join(".ssh"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            fs::symlink_metadata(home.join(".gemini/config"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let data = home.join(".gemini/antigravity-cli");
        assert!(
            !fs::symlink_metadata(&data)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_to_string(data.join("settings.json")).unwrap(),
            "{\"model\":\"x\"}"
        );
        assert!(!data.join(AGY_TOKEN).exists(), "credentials never copy");

        // Something added to the real home later shows up on the next launch,
        // except per-account markers like `antigravity-unified-session`.
        fs::write(store.real_home().join(".newrc"), "").unwrap();
        let real_unified = store
            .real_home()
            .join(".gemini")
            .join(AGY_UNIFIED_SESSION_FILE);
        fs::write(&real_unified, "").unwrap();
        // Even if an older muxloom version symlinked it, prepare() cleans it up.
        let profile_unified = home.join(".gemini").join(AGY_UNIFIED_SESSION_FILE);
        link(&real_unified, &profile_unified).unwrap();
        store.prepare(Some("work")).unwrap();
        assert!(home.join(".newrc").exists());
        assert!(
            fs::symlink_metadata(&profile_unified).is_err(),
            "unified session marker must not be symlinked across profiles"
        );

        let listed = store.list();
        assert_eq!(listed[0].name, "default");
        assert!(listed[0].signed_in);
        assert_eq!(listed[1].name, "work");
        assert!(!listed[1].signed_in);
        assert_eq!(store.profile_of(&data.join("x")).as_deref(), Some("work"));
        assert_eq!(store.profile_of(&store.real_home().join("x")), None);

        // Deleting a profile leaves everything its links pointed at alone.
        store.set_active(Some("work")).unwrap();
        assert_eq!(store.active().as_deref(), Some("work"));
        store.delete("work").unwrap();
        assert!(!home.exists());
        assert!(store.real_home().join(".gitconfig").is_file());
        assert!(store.real_home().join(".gemini/config").is_dir());
        assert_eq!(store.active(), None);
        fs::remove_dir_all(base).unwrap();
    }

    // Profiles are made of symbolic links, which only unix offers here.
    #[cfg(unix)]
    #[test]
    fn a_conversation_follows_its_newest_copy() {
        let (base, store) = store("bring");
        let work = store.create("work").unwrap();
        write_conversation(store.real_home(), "conv-1", "first");
        fs::write(
            store
                .real_home()
                .join(".gemini/antigravity-cli/conversations/conv-1.db-wal"),
            "log",
        )
        .unwrap();

        assert_eq!(
            store.bring_conversation("conv-1", Some("work")).unwrap(),
            Some(None)
        );
        let data = work.join(".gemini/antigravity-cli");
        assert_eq!(
            fs::read_to_string(data.join("conversations/conv-1.db")).unwrap(),
            "first"
        );
        assert!(data.join("conversations/conv-1.db-wal").is_file());
        assert!(data.join("annotations/conv-1.pbtxt").is_file());
        assert!(
            data.join("brain/conv-1/.system_generated/logs/transcript.jsonl")
                .is_file()
        );
        assert_eq!(
            fs::read_to_string(data.join("history.jsonl"))
                .unwrap()
                .lines()
                .count(),
            1
        );
        // Already the newest copy: nothing moves.
        assert_eq!(
            store.bring_conversation("conv-1", Some("work")).unwrap(),
            None
        );

        // The conversation went on in `work`; going back brings that copy home,
        // and a store with no log any more drops the stale one.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::remove_file(data.join("conversations/conv-1.db-wal")).unwrap();
        write_conversation(&work, "conv-1", "second");
        assert_eq!(
            store.bring_conversation("conv-1", None).unwrap(),
            Some(Some("work".into()))
        );
        let home = store.real_home().join(".gemini/antigravity-cli");
        assert_eq!(
            fs::read_to_string(home.join("conversations/conv-1.db")).unwrap(),
            "second"
        );
        assert!(!home.join("conversations/conv-1.db-wal").exists());
        let history = fs::read_to_string(home.join("history.jsonl")).unwrap();
        assert_eq!(history.lines().count(), 2, "{history}");

        assert!(store.bring_conversation("../x", None).is_err());
        assert_eq!(store.bring_conversation("missing", None).unwrap(), None);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn parses_agy_usage_json_with_preamble_and_builds_summary() {
        let raw = concat!(
            "Checking quota...\n",
            r#"{
              "status": "SUCCESS",
              "command": {
                "name": "usage",
                "data": {
                  "groups": [
                    {
                      "name": "Gemini Models",
                      "buckets": [
                        { "id": "gemini-weekly", "window": "weekly", "remaining_fraction": 0.89803379, "reset_time": "2026-12-20T17:21:57Z" },
                        { "id": "gemini-5h", "window": "5h", "remaining_fraction": 0.69867354, "reset_time": "2026-12-14T10:31:47Z" }
                      ]
                    },
                    {
                      "name": "Claude and GPT models",
                      "buckets": [
                        { "id": "3p-weekly", "window": "weekly", "remaining_fraction": 1 },
                        { "id": "3p-5h", "window": "5h", "remaining_fraction": 1 }
                      ]
                    }
                  ]
                }
              }
            }"#
        );
        let usage = parse_agy_usage_json(raw, 1234).expect("parses usage");
        assert_eq!(usage.gemini_weekly_pct, Some(90));
        assert_eq!(usage.gemini_5h_pct, Some(70));
        assert_eq!(usage.third_party_weekly_pct, Some(100));
        assert_eq!(usage.third_party_5h_pct, Some(100));
        assert_eq!(usage.effective_remaining_pct(), Some(70));
        assert_eq!(usage.five_hour_remaining_pct(), Some(70));
        assert_eq!(usage.weekly_remaining_pct(), Some(90));
        assert_eq!(
            usage.five_hour_reset_time.as_deref(),
            Some("2026-12-14T10:31:47Z")
        );
        assert_eq!(
            usage.weekly_reset_time.as_deref(),
            Some("2026-12-20T17:21:57Z")
        );
        assert_eq!(usage.reset_time.as_deref(), Some("2026-12-14T10:31:47Z"));
        assert_eq!(usage.compact_summary().as_deref(), Some("70% 5h · 90% wk"));
        let now = parse_iso8601_unix_secs("2026-12-14T06:36:47Z").unwrap();
        assert_eq!(
            usage.detailed_summary_at(now).as_deref(),
            Some("70% 5h (3h55m) · 90% wk (6d10h)")
        );
        assert_eq!(usage.updated_at, 1234);

        // ISO-8601 offset & fractional seconds parsing + boundary countdowns.
        assert_eq!(parse_iso8601_unix_secs("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_iso8601_unix_secs("2026-12-31T00:00:00.987Z"),
            parse_iso8601_unix_secs("2026-12-30T16:00:00-08:00")
        );
        assert_eq!(
            format_reset_countdown(
                "2026-12-31T01:00:00Z",
                parse_iso8601_unix_secs("2026-12-31T01:00:00Z").unwrap()
            )
            .as_deref(),
            Some("now")
        );
        assert_eq!(
            format_reset_countdown(
                "2026-12-31T01:00:30Z",
                parse_iso8601_unix_secs("2026-12-31T01:00:00Z").unwrap()
            )
            .as_deref(),
            Some("<1m")
        );
        assert_eq!(
            format_reset_countdown(
                "2026-12-31T01:42:00Z",
                parse_iso8601_unix_secs("2026-12-31T01:00:00Z").unwrap()
            )
            .as_deref(),
            Some("42m")
        );

        let error_json = r#"{"status":"ERROR","message":"not logged in"}"#;
        assert!(parse_agy_usage_json(error_json, 1).is_none());
    }

    #[test]
    fn load_balancer_ranks_quota_avoids_exhausted_and_breaks_ties_by_live_sessions() {
        let u = |h: u8, w: u8| {
            Some(ProfileUsage {
                gemini_5h_pct: Some(h),
                gemini_weekly_pct: Some(w),
                third_party_5h_pct: Some(100),
                third_party_weekly_pct: Some(100),
                updated_at: 100,
                ..ProfileUsage::default()
            })
        };
        let profiles = vec![
            ProfileInfo {
                name: "default".into(),
                active: true,
                signed_in: true,
                usage: u(60, 80),
            },
            ProfileInfo {
                name: "xinyi".into(),
                active: false,
                signed_in: true,
                usage: u(95, 95),
            },
            ProfileInfo {
                name: "empty".into(),
                active: false,
                signed_in: false,
                usage: u(100, 100),
            },
            ProfileInfo {
                name: "exhausted".into(),
                active: false,
                signed_in: true,
                usage: u(0, 90),
            },
        ];
        assert!(can_load_balance(&profiles));
        let counts = HashMap::new();
        assert_eq!(
            pick_load_balanced(&profiles, &counts).as_deref(),
            Some("xinyi")
        );

        // When two accounts have identical quota, fewer live sessions wins.
        let tied = vec![
            ProfileInfo {
                name: "default".into(),
                active: false,
                signed_in: true,
                usage: u(100, 100),
            },
            ProfileInfo {
                name: "xinyi".into(),
                active: false,
                signed_in: true,
                usage: u(100, 100),
            },
        ];
        assert!(machine_active_is_auto(&tied));
        let mut counts = HashMap::new();
        counts.insert("default".to_string(), 2);
        counts.insert("xinyi".to_string(), 0);
        assert_eq!(pick_load_balanced(&tied, &counts).as_deref(), Some("xinyi"));

        // Active session pressure spreads parallel subagents across healthy accounts
        // even when one account is 2% higher in cached quota, while still keeping
        // large quota advantages intact.
        let near_equal = vec![
            ProfileInfo {
                name: "default".into(),
                active: false,
                signed_in: true,
                usage: u(100, 100),
            },
            ProfileInfo {
                name: "xinyi".into(),
                active: false,
                signed_in: true,
                usage: u(98, 98),
            },
        ];
        let mut one_on_default = HashMap::new();
        one_on_default.insert("default".to_string(), 1);
        assert_eq!(
            pick_load_balanced(&near_equal, &one_on_default).as_deref(),
            Some("xinyi"),
            "1 live session on 100% yields to idle 98% account"
        );
        assert_eq!(
            pick_load_balanced(&profiles, &{
                let mut c = HashMap::new();
                c.insert("xinyi".to_string(), 1);
                c
            })
            .as_deref(),
            Some("xinyi"),
            "95% with 1 live session still beats 60% idle"
        );

        // Only one signed-in profile: load balancing is disabled.
        let single = vec![
            ProfileInfo {
                name: "default".into(),
                active: true,
                signed_in: true,
                usage: u(100, 100),
            },
            ProfileInfo {
                name: "work".into(),
                active: false,
                signed_in: false,
                usage: None,
            },
        ];
        assert!(!can_load_balance(&single));
        assert!(!machine_active_is_auto(&single));
    }

    #[cfg(unix)]
    #[test]
    fn auto_active_mode_requires_two_signed_in_profiles_and_clears_on_delete() {
        let (base, store) = store("auto-mode");
        let work = store.create("work").unwrap();
        // Only default is signed in so far: activating auto must be refused.
        assert!(store.set_active(Some(AUTO_PROFILE)).is_err());

        // Sign in `work`: now auto is allowed and reported with all rows inactive.
        fs::write(
            work.join(".gemini/antigravity-cli/antigravity-oauth-token-unified"),
            "token",
        )
        .unwrap();
        store.set_active(Some(AUTO_PROFILE)).unwrap();
        assert!(store.active_is_auto());
        assert_eq!(store.active(), None);
        let listed = store.list();
        assert!(can_load_balance(&listed));
        assert!(machine_active_is_auto(&listed));
        assert!(listed.iter().all(|p| !p.active));

        // Deleting `work` drops below 2 signed-in profiles and exits auto mode.
        store.delete("work").unwrap();
        assert!(!store.active_is_auto());
        let listed = store.list();
        assert!(!can_load_balance(&listed));
        assert!(listed[0].active);
        fs::remove_dir_all(base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn profile_rename_preserves_account_conversations_active_flag_and_usage_cache() {
        let (base, store) = store("rename");
        let old_home = store.create("old_acct").unwrap();
        fs::write(
            old_home.join(".gemini/antigravity-cli/antigravity-oauth-token-unified"),
            "token-old",
        )
        .unwrap();
        write_conversation(&old_home, "conv-rename-1", "preserved");
        store.set_active(Some("old_acct")).unwrap();

        let mut cache = HashMap::new();
        cache.insert(
            "old_acct".to_string(),
            ProfileUsage {
                gemini_5h_pct: Some(77),
                gemini_weekly_pct: Some(88),
                updated_at: 42,
                ..ProfileUsage::default()
            },
        );
        store.save_usage_cache(&cache);

        // Reserved and invalid names are rejected cleanly.
        assert!(store.rename("default", "something").is_err());
        assert!(store.rename("auto", "something").is_err());
        assert!(store.rename("old_acct", "default").is_err());
        assert!(store.rename("old_acct", "auto").is_err());
        assert!(store.rename("old_acct", "BadName").is_err());
        assert!(store.rename("missing", "valid").is_err());

        let _other = store.create("taken").unwrap();
        assert!(store.rename("old_acct", "taken").is_err());

        // Rename to `new_acct` moves the directory, active pointer, and usage cache.
        store.rename("old_acct", "new_acct").unwrap();
        assert!(!store.exists(Some("old_acct")));
        assert!(store.exists(Some("new_acct")));
        assert_eq!(store.active().as_deref(), Some("new_acct"));

        let new_home = store.home(Some("new_acct")).unwrap();
        assert_eq!(
            fs::read_to_string(
                new_home.join(".gemini/antigravity-cli/conversations/conv-rename-1.db")
            )
            .unwrap(),
            "preserved"
        );
        let listed = store.list();
        let renamed = listed
            .iter()
            .find(|p| p.name == "new_acct")
            .expect("renamed profile listed");
        assert!(renamed.active);
        assert!(renamed.signed_in);
        assert_eq!(
            renamed.usage.as_ref().and_then(|u| u.gemini_5h_pct),
            Some(77)
        );
        assert!(listed.iter().all(|p| p.name != "old_acct"));

        fs::remove_dir_all(base).unwrap();
    }
}
