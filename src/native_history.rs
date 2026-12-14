//! What an agent CLI records about its own sessions.
//!
//! Codex, Claude Code and pi each keep a transcript of every session they run,
//! and each names the session in it. OpenCode keeps the same thing as rows in a
//! store of its own. muxloom reads all of it in four places (the resume picker,
//! the backup index, the session list, and the recap under it), so the rules
//! for reading one live here rather than in each reader.
//!
//! Nothing here talks to a session. Three of the four runtimes wrote files, so
//! reading them is reading files, and the reading is bounded: transcripts reach
//! tens of megabytes, so a scan looks at the end of a file, not the file. The
//! fourth wrote a database with its provider credentials in it, so muxloom asks
//! OpenCode for the conversation instead of opening the file - see
//! [`opencode_query`].

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::model::AgentKind;

/// How much of a transcript's end is read. Both CLIs write one JSON object per
/// line and append forever, so the latest exchange is found by reading the end.
const TAIL_BYTES: u64 = 256 * 1024;
/// How far back a scan may reach when the end of a transcript held nothing the
/// agent itself said. What crowds the last exchange out of the window is the
/// runtime's own bookkeeping - tool results, attachments, the modes and titles
/// and prompt echoes filed alongside the conversation - and it can run to a few
/// hundred kilobytes at a stretch. Reading only [`TAIL_BYTES`] then reports a
/// conversation as silent when it is not.
const TAIL_CEILING: u64 = 4 * 1024 * 1024;
/// How much of the start is read to find out when the conversation began.
/// Claude Code writes its first timestamped line inside the first kilobyte;
/// this leaves room for a transcript that opens with something larger.
const HEAD_BYTES: u64 = 64 * 1024;
/// How far into a transcript a scan may read for its opening facts: where it
/// ran, when it began, and the first thing the person said in it.
///
/// The first two are on the first line. The third is not, and it is the one
/// that carries the weight - the first words are what tell two agents started
/// seconds apart apart, and the only thing that can take a transcript back off
/// a session that claimed it wrongly (see [`assign_threads`]). A runtime writes
/// a great deal under the person's role before the person says anything: the
/// environment it was handed, files read into the conversation, everything a
/// resumed session carries over. Measured on this machine, 110 of 248 Codex
/// rollouts open their first real sentence further in than [`HEAD_BYTES`], one
/// of them 2.4 MB in - and a window that stops short does not report a late
/// answer, it reports no answer, which reads as a session that never said
/// anything and is matched on timing alone.
///
/// A scan stops at the line that answers it, so this is what one is allowed to
/// read and not what it costs: a transcript that opens normally is done inside
/// a single buffer.
const HEAD_CEILING: u64 = 8 * 1024 * 1024;
/// How many transcripts one scan opens, newest first. A folder accumulates
/// every conversation ever held in it; the ones a live session could be
/// writing are at the top of that list.
const MAX_SCANNED: usize = 64;
/// How many of OpenCode's conversations one query asks for. It keeps every
/// conversation ever held on the machine in one store rather than a folder per
/// working directory, so this bound spans every folder at once and is set well
/// above [`MAX_SCANNED`] to leave room for the folders nobody is asking about.
pub const OPENCODE_SCANNED: usize = 200;
/// How much of a message is kept, matching what a screen-scraped recap keeps.
const MAX_MESSAGE_CHARS: usize = 180;
/// A session and the transcript it writes begin with the same keystroke, but
/// not in the same instant - the CLI has to start first, and a transcript can
/// be stamped a moment before muxloom records the launch. Anything inside this
/// much slack counts as "started together".
pub const START_GRACE_MS: u64 = 30_000;
/// How much of a conversation's first words both accounts have to share an
/// understanding of before agreement or contradiction means anything. "yes"
/// and "no" are real first words, but they tell nothing about which of two
/// transcripts heard them.
pub const MIN_FIRST_TEXT_CHARS: usize = 12;

/// One conversation as its CLI recorded it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeThread {
    /// What the CLI knows it by, which is what `--resume` takes.
    pub id: String,
    pub path: PathBuf,
    /// The folder the CLI recorded for itself, normalized.
    pub cwd: String,
    /// When the CLI says the conversation began (epoch ms), or 0 when the
    /// transcript never said - such a thread is only ever claimed by id.
    pub started_at: u64,
    /// When the transcript last grew (epoch ms).
    pub updated_at: u64,
    /// The thread this one was resumed out of, for the CLIs that fork.
    pub forked_from: Option<String>,
    /// The name the CLI gave the conversation.
    pub title: Option<String>,
    /// The last thing the agent said in it.
    pub last_message: Option<String>,
    /// The first thing the person said in it, as recorded near the start of
    /// the transcript. It is the thread's own account of who was talking to
    /// it first, which is what tells one sibling's conversation from another
    /// when two agents start in one folder seconds apart.
    pub first_message: Option<String>,
}

/// Every thread in `cwd` that has been written to since `since` (epoch ms).
///
/// `since` only bounds the reading: a caller decides for itself which of these
/// belongs to which session, because a folder can hold several conversations
/// at once and some of them belong to nobody here.
pub fn threads_for(kind: AgentKind, cwd: &str, since: u64) -> Vec<NativeThread> {
    let Some(home) = crate::config::home_dir_option() else {
        return Vec::new();
    };
    match kind {
        AgentKind::Claude => claude_threads(&home.join(".claude").join("projects"), cwd, since),
        AgentKind::Codex => codex_threads(&home.join(".codex"), cwd, since),
        AgentKind::Pi => pi_threads(&home.join(".pi").join("agent").join("sessions"), cwd, since),
        AgentKind::OpenCode => opencode_threads(cwd, since),
        AgentKind::Agy => agy_threads_everywhere(&home, cwd, since),
        // A terminal keeps no transcript of its own; muxloom's history is all
        // there is to read.
        AgentKind::Terminal => Vec::new(),
    }
}

/// The conversations a runtime has held in `cwd`, newest first, at most
/// `limit`: what a resume picker lists.
///
/// [`threads_for`] reads the transcripts written most recently anywhere, which
/// is where a live session's own is. A picker wants the folder's own instead,
/// however long ago they were written, and for Codex those are not the same
/// thing: it files rollouts by date rather than by folder, so the newest few
/// dozen on the machine can all belong to somewhere else, and a quiet folder's
/// conversations never made the cut. So Codex is walked newest day first and
/// filtered as it goes, until the folder has enough or the walk has opened as
/// many rollouts as one listing is allowed. Claude Code and pi keep a folder
/// per working directory, and that folder is all there is to read.
///
/// OpenCode keeps its conversations in a store only OpenCode reads, and is
/// asked for them elsewhere.
pub fn resumable(kind: AgentKind, cwd: &str, limit: usize) -> Vec<NativeThread> {
    let Some(home) = crate::config::home_dir_option() else {
        return Vec::new();
    };
    let limit = limit.clamp(1, MAX_SCANNED);
    let mut threads = match kind {
        AgentKind::Claude => claude_threads(&home.join(".claude").join("projects"), cwd, 0),
        AgentKind::Pi => pi_threads(&home.join(".pi").join("agent").join("sessions"), cwd, 0),
        AgentKind::Codex => codex_resumable(&home.join(".codex"), cwd, limit),
        AgentKind::Agy => agy_threads_everywhere(&home, cwd, 0),
        AgentKind::OpenCode => opencode_threads(cwd, 0),
        AgentKind::Terminal => Vec::new(),
    };
    threads.sort_by_key(|thread| Reverse(thread.updated_at));
    threads.truncate(limit);
    threads
}

/// How many rollouts one Codex listing opens at most. Each costs a few lines of
/// reading; a machine that has used Codex daily for a year holds thousands, and
/// a picker that waits on all of them is the slowness it exists to end.
const CODEX_LISTING_OPENS: usize = 2_000;

fn codex_resumable(codex_home: &Path, cwd: &str, limit: usize) -> Vec<NativeThread> {
    let cwd = normalize_path(cwd);
    let names = codex_names(codex_home);
    // Ordered by when each rollout was last written, not by the day folder it
    // sits in: a conversation resumed today is still filed under the day it
    // began, and walking the days newest first would reach it last. Telling
    // the order costs a stat per file, which is nothing beside opening one.
    let mut files: Vec<(PathBuf, u64)> = Vec::new();
    for day in codex_day_folders(&codex_home.join("sessions")) {
        let Ok(entries) = fs::read_dir(&day) else {
            continue;
        };
        files.extend(entries.flatten().filter_map(|entry| {
            let path = entry.path();
            if path.extension().is_none_or(|kind| kind != "jsonl") {
                return None;
            }
            let stamped = entry
                .metadata()
                .ok()
                .and_then(|metadata| metadata.modified().ok())
                .and_then(as_epoch_ms)?;
            Some((path, stamped))
        }));
    }
    files.sort_by_key(|(_, updated_at)| Reverse(*updated_at));
    files
        .into_iter()
        .take(CODEX_LISTING_OPENS)
        .filter_map(|(path, updated_at)| codex_thread(&path, updated_at, &names))
        .filter(|thread| same_cwd(&thread.cwd, &cwd))
        .take(limit)
        .collect()
}

/// Read one conversation that is already spoken for. A session that knows which
/// one is its own never rescans the folder for it.
pub fn reread(kind: AgentKind, path: &Path, id: &str) -> Option<NativeThread> {
    if kind == AgentKind::Agy {
        let root = match agy_root_of(path, id) {
            Some(root) => root,
            None => crate::config::home_dir_option()?
                .join(".gemini")
                .join("antigravity-cli"),
        };
        let index = agy_history_index(&root.join("history.jsonl"));
        let entry = index.get(id);
        let fallback_entry = entry.is_none().then(|| AgyHistoryEntry {
            cwd: agy_db_workspace(&root, id).unwrap_or_default(),
            started_at: 0,
            updated_at: 0,
            first_message: None,
            last_message: None,
        });
        let file_updated = last_written(path).unwrap_or(0);
        let updated_at = file_updated.max(entry.map(|entry| entry.updated_at).unwrap_or(0));
        if updated_at == 0 && entry.is_none() {
            return None;
        }
        return agy_thread_with_entry(path, id, updated_at, entry.or(fallback_entry.as_ref()));
    }
    let updated_at = last_written(path)?;
    match kind {
        AgentKind::Claude => claude_thread(path, updated_at),
        AgentKind::Codex => {
            let names = codex_names(&crate::config::home_dir_option()?.join(".codex"));
            codex_thread(path, updated_at, &names)
        }
        AgentKind::Pi => pi_thread(path, updated_at),
        // Nothing here is a file of its own, so the id is what picks the
        // conversation back out of the store the whole machine shares.
        AgentKind::OpenCode => opencode_snapshot()
            .into_iter()
            .find(|thread| thread.id == id),
        AgentKind::Agy | AgentKind::Terminal => None,
    }
}

/// The thread a launch was told to reopen, read out of the command line the
/// daemon is about to run: `claude --resume <id>`, `codex resume <id>`,
/// `pi --session <id>`, `opencode --session <id>`, `agy --resume <id>`.
pub fn resume_seed(kind: AgentKind, args: &[String]) -> Option<String> {
    if kind == AgentKind::Codex {
        let pos = args.iter().position(|argument| argument == "resume")?;
        let mut index = pos + 1;
        while let Some(token) = args.get(index) {
            if token == "--" {
                let id = args.get(index + 1)?;
                return (!id.is_empty()).then(|| id.clone());
            }
            if !token.starts_with('-') {
                return (!token.is_empty()).then(|| token.clone());
            }
            // Value-taking Codex flags placed after `resume` (when not using `=`).
            let takes_value = !token.contains('=')
                && matches!(
                    token.as_str(),
                    "-m" | "--model"
                        | "-c"
                        | "--config"
                        | "-p"
                        | "--profile"
                        | "-s"
                        | "--sandbox"
                        | "-a"
                        | "--ask-for-approval"
                        | "-C"
                        | "--cd"
                        | "--add-dir"
                        | "-i"
                        | "--image"
                        | "--oss"
                );
            index += if takes_value { 2 } else { 1 };
        }
        return None;
    }
    let flags: &[&str] = match kind {
        AgentKind::Claude => &["--resume", "-r"],
        AgentKind::Pi => &["--session"],
        AgentKind::OpenCode => &["--session", "-s"],
        AgentKind::Agy => &["--resume", "--conversation", "-r"],
        AgentKind::Codex | AgentKind::Terminal => return None,
    };
    for (index, argument) in args.iter().enumerate() {
        for flag in flags {
            if flag.starts_with('-')
                && let Some(id) = argument
                    .strip_prefix(flag)
                    .and_then(|rest| rest.strip_prefix('='))
            {
                return (!id.is_empty()).then(|| id.to_string());
            }
            if argument == flag {
                let id = args.get(index + 1)?;
                return (!id.is_empty() && !id.starts_with('-')).then(|| id.clone());
            }
        }
    }
    None
}

/// What the daemon knows about one session when it asks which transcript is
/// its own.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionFacts {
    /// When it was launched, in milliseconds - the clock every transcript
    /// here keeps. A session records its own launch in seconds, so whoever
    /// fills this in has to convert.
    pub created_at: u64,
    /// The thread the launch was told to reopen.
    pub seed: Option<String>,
    /// The thread it is already reading, or was reading before a restart.
    pub claimed: Option<String>,
    /// Threads it has been moved off and must not drift back onto.
    pub abandoned: Vec<String>,
    /// The first substantial thing the daemon saw typed into this session.
    /// The transcript a session is writing records the same words as the
    /// first thing the person said, so a session carrying this can check its
    /// claim against content instead of timing, and can be re-matched when a
    /// crossed claim contradicts what it was actually asked.
    pub first_prompt: Option<String>,
}

/// Which thread each session is writing, as an index into `threads`.
///
/// Several agents of the same kind can be running in one folder, and the
/// folder holds the transcripts of every conversation ever held there, so this
/// is a matching problem rather than a lookup. In order of how much it is
/// worth trusting:
///
/// 1. A session already on a thread stays on it. Rematching every round would
///    let a newly started sibling take an older session's conversation away.
///    A claim is only ever given up on positive evidence: the transcript's
///    own first recorded words contradicting what this session was asked to
///    do. That is the crossed claim - two siblings started together each
///    matched to the other's conversation, which timing cannot see and the
///    first messages can. A session that has no account of what it was asked
///    can never raise that contradiction, so its claim yields to one thing
///    only: a sibling whose own opening words are the ones the transcript
///    recorded. Ownership shown outranks ownership inherited.
/// 2. A session launched to resume a thread gets that thread, or - for a CLI
///    that opens a fresh file when it resumes - the newest fork descended from
///    it.
/// 3. What the daemon typed into a session and what a transcript recorded as
///    the first thing said in it are the same words, so a session that knows
///    what it was asked pairs with the free thread that agrees with it, when
///    each has exactly one such partner. Two agents started seconds apart are
///    told apart by their words, not by their timing.
/// 4. Whatever is left is matched by when it began: the session and the
///    transcript that started closest together are paired off first, then the
///    next closest, and so on. A transcript that began before every session
///    here belongs to an agent muxloom did not launch, and is left alone. A
///    session released by its own contradiction does not fall straight back
///    onto the thread it just released.
pub fn assign_threads(sessions: &[SessionFacts], threads: &[NativeThread]) -> Vec<Option<usize>> {
    let mut picks = vec![None; sessions.len()];
    let mut taken = vec![false; threads.len()];
    // Per session, the thread its claim contradicted: freed for the sibling
    // that actually owns it, and barred from this session's timing round.
    let mut released = vec![None; sessions.len()];

    for (index, session) in sessions.iter().enumerate() {
        let Some(claimed) = session.claimed.as_deref() else {
            continue;
        };
        if session.abandoned.iter().any(|id| id == claimed) {
            continue;
        }
        let Some(found) = threads.iter().position(|thread| thread.id == claimed) else {
            continue;
        };
        if taken[found] {
            continue;
        }
        // Lock-in by default; contradiction is the one way off.
        if first_text_agreement(
            session.first_prompt.as_deref(),
            threads[found].first_message.as_deref(),
        ) == FirstText::Contradict
        {
            released[index] = Some(found);
            continue;
        }
        // A session that never recorded what it was asked cannot produce the
        // contradiction above, whatever it is holding. Adoption produces
        // exactly that session every time - the daemon that hears a child's
        // opening words is the one that spawned it, so a session inherited
        // from an earlier generation carries a claim it has no account of.
        // Unfalsifiable and taken on timing, it is the claim likeliest to be
        // wrong, and the one that stays wrong: nothing here can ever move it.
        //
        // It still holds the thread against all comers but one - a sibling
        // whose own opening words are the words this transcript opens with.
        // That is ownership shown rather than assumed, and it has to outrank
        // an inherited guess, or the session that really is writing the
        // conversation never gets it while another wears its name for good.
        if session.first_prompt.is_none()
            && sessions.iter().enumerate().any(|(other, sibling)| {
                other != index
                    && first_text_agreement(
                        sibling.first_prompt.as_deref(),
                        threads[found].first_message.as_deref(),
                    ) == FirstText::Match
            })
        {
            released[index] = Some(found);
            continue;
        }
        picks[index] = Some(found);
        taken[found] = true;
    }

    for (index, session) in sessions.iter().enumerate() {
        if picks[index].is_some() {
            continue;
        }
        let Some(seed) = session.seed.as_deref() else {
            continue;
        };
        if let Some(found) = newest_descendant(
            threads,
            seed,
            session.created_at,
            &taken,
            &session.abandoned,
        ) {
            picks[index] = Some(found);
            taken[found] = true;
        }
    }

    // First-message correlation. A thread claimed by nobody, or released by
    // its holder's contradiction, is recognized by the words it opens with -
    // but only where the pairing is one to one. Where two transcripts begin
    // with the same sentence no content picks a winner, and timing does the
    // best it can below.
    let candidates = sessions
        .iter()
        .enumerate()
        .map(|(index, session)| {
            if picks[index].is_some() {
                return Vec::new();
            }
            threads
                .iter()
                .enumerate()
                .filter(|(thread_index, thread)| {
                    !taken[*thread_index]
                        && released[index] != Some(*thread_index)
                        && !session.abandoned.contains(&thread.id)
                        && first_text_agreement(
                            session.first_prompt.as_deref(),
                            thread.first_message.as_deref(),
                        ) == FirstText::Match
                })
                .map(|(thread_index, _)| thread_index)
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    for (index, matches) in candidates.iter().enumerate() {
        let [only] = matches.as_slice() else {
            continue;
        };
        if candidates
            .iter()
            .filter(|other| other.contains(only))
            .count()
            == 1
        {
            picks[index] = Some(*only);
            taken[*only] = true;
        }
    }

    // A contradicted claim is given up only where the release went
    // somewhere: if no sibling proved ownership of the thread by its words
    // and no better thread matched this session either, the contradiction
    // says only that this session's account of its opening is missing or
    // mistaken - a prompt delivered as a CLI argument is never heard by the
    // recorder, a transcript may not have said its first thing yet - and a
    // claim is worth more than a doubt. It goes back where it was, rather
    // than the session wandering to whatever timing prefers.
    for (index, original) in released.iter().enumerate() {
        if picks[index].is_some() {
            continue;
        }
        let Some(found) = original else {
            continue;
        };
        if !taken[*found] {
            picks[index] = Some(*found);
            taken[*found] = true;
        }
    }

    // Every pairing still allowed, nearest in time first. This is what is
    // left when a session knows nothing of what it was asked and a transcript
    // said nothing of who spoke first: two agents started seconds apart are
    // only told apart by which transcript appeared closest to which launch.
    let mut pairings = Vec::new();
    for (index, session) in sessions.iter().enumerate() {
        // A session told to reopen a specific conversation must never fall back
        // to timing and steal a sibling's brand-new thread while its own seed
        // is untouched or not yet visible.
        if picks[index].is_some() || session.seed.is_some() {
            continue;
        }
        for (thread_index, thread) in threads.iter().enumerate() {
            if taken[thread_index]
                // A transcript that never said when it began can only be
                // recognized by its id.
                || thread.started_at == 0
                || session.abandoned.contains(&thread.id)
                || released[index] == Some(thread_index)
                || session.created_at > thread.started_at.saturating_add(START_GRACE_MS)
                // The clock puts the transcript near the launch; the words
                // say it opened as somebody else's conversation. The words
                // outrank the clock for a fresh claim too - a stranger
                // started in this folder seconds ago is exactly what timing
                // cannot see through, and what the first words can.
                || first_text_agreement(
                    session.first_prompt.as_deref(),
                    thread.first_message.as_deref(),
                ) == FirstText::Contradict
            {
                continue;
            }
            pairings.push((
                thread.started_at.abs_diff(session.created_at),
                index,
                thread_index,
            ));
        }
    }
    pairings.sort_unstable();
    for (_, index, thread_index) in pairings {
        if picks[index].is_none() && !taken[thread_index] {
            picks[index] = Some(thread_index);
            taken[thread_index] = true;
        }
    }
    picks
}

/// How the two accounts of a conversation's opening line stand together:
/// what the daemon typed into a session, and what the transcript recorded as
/// the first thing the person said in it. The daemon reads it too, to tell a
/// claim that has been weighed from one still going on the clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstText {
    /// The same words, one account carrying the other.
    Match,
    /// One account is missing, or both are too short to mean anything. Says
    /// nothing either way, and leaves the claim and the timing as they were.
    Unknown,
    /// Two real openings that are not the same words. The claim is on
    /// somebody else's conversation.
    Contradict,
}

pub fn first_text_agreement(prompt: Option<&str>, recorded: Option<&str>) -> FirstText {
    let (Some(prompt), Some(recorded)) = (
        prompt.and_then(clean_message),
        recorded.and_then(clean_message),
    ) else {
        return FirstText::Unknown;
    };
    let (shorter, longer) = if prompt.chars().count() <= recorded.chars().count() {
        (prompt, recorded)
    } else {
        (recorded, prompt)
    };
    if shorter.chars().count() < MIN_FIRST_TEXT_CHARS {
        return FirstText::Unknown;
    }
    // Either account can carry more than the other: a delivered envelope
    // around what was said, a preamble the CLI pinned in front of it. The
    // words are the same when one reads as the whole of the other.
    if longer.contains(&shorter) {
        FirstText::Match
    } else {
        FirstText::Contradict
    }
}

/// The furthest fork descended from `seed`, or `seed` itself. Codex opens a
/// new rollout when it resumes one, so the thread a session was told to reopen
/// is an ancestor of the thread it is now writing. A fork is only accepted if
/// it could have been started by this launch (not an older archived fork from
/// an earlier session).
fn newest_descendant(
    threads: &[NativeThread],
    seed: &str,
    session_created_at: u64,
    taken: &[bool],
    abandoned: &[String],
) -> Option<usize> {
    let mut family = vec![seed.to_string()];
    let mut index = 0;
    while index < family.len() {
        let parent = family[index].clone();
        for thread in threads {
            if thread.forked_from.as_deref() == Some(parent.as_str())
                && !family.contains(&thread.id)
            {
                family.push(thread.id.clone());
            }
        }
        index += 1;
    }
    threads
        .iter()
        .enumerate()
        .filter(|(index, thread)| {
            !taken[*index]
                && family.contains(&thread.id)
                && !abandoned.contains(&thread.id)
                && (thread.id == seed
                    || thread.started_at == 0
                    || thread.started_at.saturating_add(START_GRACE_MS) >= session_created_at)
        })
        .max_by_key(|(_, thread)| (thread.started_at, thread.updated_at))
        .map(|(index, _)| index)
}

/// Whether a message filed under the person's own role is something a person
/// actually said.
///
/// A runtime files a great deal besides. A slash command and whatever it
/// printed, the caveat pinned in front of a local command, the environment it
/// was given, a note that a turn was interrupted, the preamble of a
/// conversation carried over from one that ran out of room - all of them are
/// written down as the user speaking, and the first of them is very often the
/// first thing in the file. Take one for the name of a conversation and every
/// conversation ends up called the same thing, which is how a whole folder of
/// them came to be listed as `<local-command-caveat>Caveat: The messages
/// below...`.
///
/// Machinery gives itself away by its shape: it opens with a tag, or it is a
/// bracketed note and nothing else. The rest is a short list of the sentences
/// the runtimes write in prose. Where this guesses wrong the cost is only that
/// a reader falls through to the next thing said, which is why it leans toward
/// saying no.
pub fn is_spoken(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() || opens_with_a_tag(text) {
        return false;
    }
    if text.starts_with('[') && text.ends_with(']') {
        return false;
    }
    // A slash before a word and the line opens as a command - "/model",
    // "/fix-flaky-test" - which is how OpenCode files a bare command the
    // person typed. Speech that names a path says something before it, and
    // fractions, ratios and "and/or" never open with a slash.
    if let Some(command) = text.strip_prefix('/') {
        let word = command.split_whitespace().next().unwrap_or("");
        if !word.is_empty()
            && word.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '-' | '_')
            })
        {
            return false;
        }
    }
    const WRITTEN_BY_THE_RUNTIME: [&str; 3] = [
        "caveat: the messages below were generated by the user",
        "this session is being continued from a previous conversation",
        "please continue the conversation from where we left it off",
    ];
    // However the runtime broke the line, the words are the same.
    let opening = text
        .split_whitespace()
        .take(12)
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    !WRITTEN_BY_THE_RUNTIME
        .iter()
        .any(|preamble| opening.starts_with(preamble))
}

/// `<local-command-stdout>`, `<environment_context>`, `<system-reminder>`: a
/// tag name and nothing exotic in it. A person who really does open with
/// `<div>` loses nothing but the chance to name a conversation after it.
fn opens_with_a_tag(text: &str) -> bool {
    let Some(rest) = text.strip_prefix('<') else {
        return false;
    };
    let Some(end) = rest.find('>') else {
        return false;
    };
    let name = &rest[..end];
    !name.is_empty()
        && name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
}

/// The name Claude Code gives a session today.
///
/// It is written on a line of its own and rewritten as the conversation goes
/// on, so a reader wants the *last* one in the file, not the first.
pub fn claude_ai_title(value: &Value) -> Option<&str> {
    (value.get("type").and_then(Value::as_str) == Some("ai-title"))
        .then(|| value.get("aiTitle").and_then(Value::as_str))
        .flatten()
        .map(str::trim)
        .filter(|title| !title.is_empty())
}

/// The name older Claude Code builds gave a session: a compaction summary, or
/// a title the user typed. Written once, so the first one found is the one.
pub fn claude_legacy_title(value: &Value) -> Option<&str> {
    value
        .get("summary")
        .and_then(Value::as_str)
        .or_else(|| value.get("customTitle").and_then(Value::as_str))
        .map(str::trim)
        .filter(|title| !title.is_empty())
}

fn claude_threads(projects: &Path, cwd: &str, since: u64) -> Vec<NativeThread> {
    let cwd = normalize_path(cwd);
    let mut slugs = vec![claude_project_slug(&cwd)];
    if let Ok(canonical) = fs::canonicalize(&cwd) {
        let canonical_str = normalize_path(&canonical.to_string_lossy());
        let canonical_slug = claude_project_slug(&canonical_str);
        if !slugs.contains(&canonical_slug) {
            slugs.push(canonical_slug);
        }
    }
    let mut files = Vec::new();
    for slug in slugs {
        files.extend(recent_files(&projects.join(slug), since));
    }
    files.sort_by_key(|(_, updated_at)| Reverse(*updated_at));
    files.truncate(MAX_SCANNED);
    files
        .into_iter()
        .filter_map(|(path, updated_at)| claude_thread(&path, updated_at))
        .filter(|thread| same_cwd(&thread.cwd, &cwd))
        .collect()
}

/// Claude Code names a project folder after the path, with every character
/// that is not a letter or a digit replaced by a dash. That is lossy - two
/// folders can produce one name - so this only says where to look, and what
/// the transcript itself says about its cwd decides.
pub(crate) fn claude_project_slug(cwd: &str) -> String {
    cwd.chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '-'
            }
        })
        .collect()
}

fn claude_thread(path: &Path, updated_at: u64) -> Option<NativeThread> {
    let mut id = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(str::to_string);
    let mut cwd = None;
    let mut started_at = 0;
    let mut first_message = None;
    scan_head(path, |value| {
        if cwd.is_none() {
            cwd = value.get("cwd").and_then(Value::as_str).map(normalize_path);
        }
        if started_at == 0 {
            started_at = value
                .get("timestamp")
                .and_then(Value::as_str)
                .and_then(parse_timestamp)
                .unwrap_or(0);
        }
        if first_message.is_none() {
            first_message = claude_user_text(value).and_then(clean_message);
        }
        cwd.is_some() && started_at != 0 && first_message.is_some()
    })?;

    let mut title = None;
    let mut legacy_title = None;
    let mut last_message = None;
    widening_tail(path, |text| {
        title = None;
        legacy_title = None;
        last_message = None;
        for value in text.lines().filter_map(parse_line) {
            // The id and the working directory belong to the whole file, so a
            // wider look can only confirm what an earlier one already said.
            if id.is_none() {
                id = value
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            if cwd.is_none() {
                cwd = value.get("cwd").and_then(Value::as_str).map(normalize_path);
            }
            if let Some(named) = claude_ai_title(&value) {
                title = clean_message(named);
            }
            if legacy_title.is_none() {
                legacy_title = claude_legacy_title(&value).and_then(clean_message);
            }
            if let Some(said) = claude_assistant_text(&value) {
                last_message = Some(said);
            }
        }
        last_message.is_some()
    })?;

    Some(NativeThread {
        id: id?,
        path: path.to_path_buf(),
        cwd: cwd.unwrap_or_default(),
        started_at,
        updated_at,
        // Claude Code keeps writing the same file when it resumes one, so a
        // transcript here is never a fork of another.
        forked_from: None,
        title: title.or(legacy_title),
        last_message,
        first_message,
    })
}

/// What the person themselves said on a transcript line, if that is what it
/// is. The runtimes file a great deal under the person's role besides what
/// they said - see [`is_spoken`] - and the first real sentence is what a
/// session's own first prompt gets matched against.
fn claude_user_text(value: &Value) -> Option<&str> {
    if value.get("type").and_then(Value::as_str) != Some("user")
        || value.get("isSidechain").and_then(Value::as_bool) == Some(true)
    {
        return None;
    }
    let content = value.get("message")?.get("content")?;
    if let Some(text) = content.as_str() {
        return is_spoken(text).then_some(text);
    }
    content
        .as_array()?
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .find(|text| is_spoken(text))
}

/// What the agent itself said on a transcript line, if that is what it is. A
/// subagent's answer goes to the agent that asked for it, not to the person
/// reading the session list, so a sidechain line says nothing here.
fn claude_assistant_text(value: &Value) -> Option<String> {
    if value.get("type").and_then(Value::as_str) != Some("assistant")
        || value.get("isSidechain").and_then(Value::as_bool) == Some(true)
    {
        return None;
    }
    let blocks = value
        .get("message")
        .and_then(|message| message.get("content"))
        .and_then(Value::as_array)?;
    blocks
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .filter_map(clean_message)
        .next_back()
}

fn codex_threads(codex_home: &Path, cwd: &str, since: u64) -> Vec<NativeThread> {
    let cwd = normalize_path(cwd);
    let names = codex_names(codex_home);
    let mut files = Vec::new();
    // Walk all day folders rather than filtering by directory mtime: resuming
    // an older conversation appends to a rollout inside the day folder it began
    // in, updating the file's mtime without touching the folder's own mtime.
    for day in codex_day_folders(&codex_home.join("sessions")) {
        files.extend(recent_files(&day, since));
    }
    files.sort_by_key(|(_, updated_at)| Reverse(*updated_at));
    files.truncate(MAX_SCANNED);
    files
        .into_iter()
        .filter_map(|(path, updated_at)| codex_thread(&path, updated_at, &names))
        .filter(|thread| same_cwd(&thread.cwd, &cwd))
        .collect()
}

/// Codex files its rollouts under `sessions/<year>/<month>/<day>`.
fn codex_day_folders(sessions: &Path) -> Vec<PathBuf> {
    let mut days = Vec::new();
    for year in sub_folders(sessions) {
        for month in sub_folders(&year) {
            for day in sub_folders(&month) {
                days.push(day);
            }
        }
    }
    days
}

/// The names Codex has given its threads, by thread id. It keeps them in one
/// small file beside the rollouts rather than in the rollouts themselves.
fn codex_names(codex_home: &Path) -> HashMap<String, String> {
    let mut names = HashMap::new();
    let Ok(index) = fs::read_to_string(codex_home.join("session_index.jsonl")) else {
        return names;
    };
    for value in index.lines().filter_map(parse_line) {
        if let (Some(id), Some(name)) = (
            value.get("id").and_then(Value::as_str),
            value.get("thread_name").and_then(Value::as_str),
        ) && let Some(name) = clean_message(name)
        {
            names.insert(id.to_string(), name);
        }
    }
    names
}

fn codex_thread(
    path: &Path,
    updated_at: u64,
    names: &HashMap<String, String>,
) -> Option<NativeThread> {
    let mut meta = None;
    let mut first_message = None;
    scan_head(path, |value| {
        if meta.is_none() && value.get("type").and_then(Value::as_str) == Some("session_meta") {
            meta = Some(value.clone());
        }
        if first_message.is_none() {
            first_message = codex_user_text(value).and_then(clean_message);
        }
        meta.is_some() && first_message.is_some()
    })?;
    let meta = meta?;
    let payload = meta.get("payload")?;
    // A subagent writes its own rollout in the same folder. It belongs to the
    // thread that spawned it, not to a session of its own.
    if payload
        .get("source")
        .and_then(|source| source.get("subagent"))
        .is_some()
    {
        return None;
    }
    let id = payload.get("id").and_then(Value::as_str)?.to_string();
    let cwd = payload
        .get("cwd")
        .and_then(Value::as_str)
        .map(normalize_path)
        .unwrap_or_default();
    let started_at = payload
        .get("timestamp")
        .and_then(Value::as_str)
        .or_else(|| meta.get("timestamp").and_then(Value::as_str))
        .and_then(parse_timestamp)
        .unwrap_or(0);
    let forked_from = payload
        .get("forked_from_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut last_message = None;
    widening_tail(path, |text| {
        last_message = None;
        for value in text.lines().filter_map(parse_line) {
            if let Some(said) = codex_agent_text(&value) {
                last_message = Some(said);
            }
        }
        last_message.is_some()
    })?;

    Some(NativeThread {
        title: names.get(&id).cloned(),
        id,
        path: path.to_path_buf(),
        cwd,
        started_at,
        updated_at,
        forked_from,
        last_message,
        first_message,
    })
}

/// What the person themselves said on a rollout line. Codex files the
/// environment it was handed as a message too; whatever is not a real
/// sentence is no one's first words - see [`is_spoken`].
fn codex_user_text(value: &Value) -> Option<&str> {
    if value.get("type").and_then(Value::as_str) != Some("event_msg") {
        return None;
    }
    let payload = value.get("payload")?;
    if payload.get("type").and_then(Value::as_str) != Some("user_message") {
        return None;
    }
    let message = payload.get("message").and_then(Value::as_str)?;
    is_spoken(message).then_some(message)
}

/// What the agent itself said on a rollout line. A subagent's activity is
/// wrapped in an event of its own and never reads as this.
fn codex_agent_text(value: &Value) -> Option<String> {
    if value.get("type").and_then(Value::as_str) != Some("event_msg") {
        return None;
    }
    let payload = value.get("payload")?;
    if payload.get("type").and_then(Value::as_str) != Some("agent_message") {
        return None;
    }
    clean_message(payload.get("message").and_then(Value::as_str)?)
}

/// Agy's conversations in `cwd` across every profile on the machine (see
/// [`crate::profiles`]), one per conversation: a conversation copied between
/// profiles is the copy written last.
fn agy_threads_everywhere(home: &Path, cwd: &str, since: u64) -> Vec<NativeThread> {
    let roots: Vec<PathBuf> = match crate::profiles::ProfileStore::installed() {
        Some(store) => store
            .homes()
            .into_iter()
            .map(|(_, home)| home.join(".gemini").join("antigravity-cli"))
            .collect(),
        None => vec![home.join(".gemini").join("antigravity-cli")],
    };
    if roots.len() == 1 {
        return agy_threads(&roots[0], cwd, since);
    }
    let mut newest: HashMap<String, NativeThread> = HashMap::new();
    for root in roots {
        for thread in agy_threads(&root, cwd, since) {
            match newest.get(&thread.id) {
                Some(held) if held.updated_at >= thread.updated_at => {}
                _ => {
                    newest.insert(thread.id.clone(), thread);
                }
            }
        }
    }
    let mut threads: Vec<NativeThread> = newest.into_values().collect();
    threads.sort_by_key(|thread| Reverse(thread.updated_at));
    threads.truncate(MAX_SCANNED);
    threads
}

/// The Agy data folder a transcript at
/// `<root>/brain/<id>/.system_generated/logs/transcript.jsonl` lives in, so a
/// conversation in another profile is read against that profile's history.
fn agy_root_of(path: &Path, id: &str) -> Option<PathBuf> {
    let logs = path.parent()?;
    let generated = logs.parent()?;
    let conversation = generated.parent()?;
    let brain = conversation.parent()?;
    (logs.file_name()? == "logs"
        && generated.file_name()? == ".system_generated"
        && conversation.file_name()? == id
        && brain.file_name()? == "brain")
        .then(|| brain.parent().map(Path::to_path_buf))
        .flatten()
}

fn agy_threads(root: &Path, cwd: &str, since: u64) -> Vec<NativeThread> {
    let cwd = normalize_path(cwd);
    let index = agy_history_index(&root.join("history.jsonl"));
    let brain = root.join("brain");
    let mut candidates = Vec::new();
    let mut seen_ids = HashSet::new();
    for (id, entry) in index {
        seen_ids.insert(id.clone());
        if !same_cwd(&entry.cwd, &cwd) {
            continue;
        }
        let path = brain
            .join(&id)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        let file_updated = last_written(&path).unwrap_or(0);
        let updated_at = file_updated.max(entry.updated_at);
        if updated_at < since {
            continue;
        }
        candidates.push((id, path, updated_at, entry));
    }
    // Conversations started via `agy --prompt-interactive` (every subagent
    // launched with `initial_prompt`) are not written to `history.jsonl` until
    // a human types interactively. Scan `brain/<id>` for transcripts absent
    // from `history.jsonl` and recover their workspace from
    // `conversations/<id>.db`.
    if let Ok(entries) = fs::read_dir(&brain) {
        let mut unindexed: Vec<(String, PathBuf, u64)> = Vec::new();
        for dir in entries.flatten() {
            let Ok(id) = dir.file_name().into_string() else {
                continue;
            };
            if seen_ids.contains(&id) {
                continue;
            }
            let path = dir
                .path()
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl");
            let Some(file_updated) = last_written(&path) else {
                continue;
            };
            if file_updated < since {
                continue;
            }
            unindexed.push((id, path, file_updated));
        }
        unindexed.sort_by_key(|(_, _, updated_at)| Reverse(*updated_at));
        for (id, path, updated_at) in unindexed.into_iter().take(MAX_SCANNED * 2) {
            let Some(ws) = agy_db_workspace(root, &id) else {
                continue;
            };
            if !same_cwd(&ws, &cwd) {
                continue;
            }
            let entry = AgyHistoryEntry {
                cwd: ws,
                started_at: 0,
                updated_at,
                first_message: None,
                last_message: None,
            };
            candidates.push((id, path, updated_at, entry));
        }
    }
    candidates.sort_by_key(|(_, _, updated_at, _)| Reverse(*updated_at));
    candidates.truncate(MAX_SCANNED);
    candidates
        .into_iter()
        .filter_map(|(id, path, updated_at, entry)| {
            agy_thread_with_entry(&path, &id, updated_at, Some(&entry))
        })
        .collect()
}

/// Extract the workspace path for an Agy conversation from its SQLite
/// `conversations/<id>.db` (or `.db-wal`) protobuf `trajectory_metadata_blob`
/// without loading multi-hundred-MB DBs: Agy writes `<id>:` followed by a
/// varint-prefixed `file://<workspace>` within the first ~512 KB.
fn agy_db_workspace(root: &Path, id: &str) -> Option<String> {
    type AgyWorkspaceCache = HashMap<PathBuf, (u64, u64, Option<String>)>;
    const WINDOW: usize = 512 * 1024;
    static CACHE: OnceLock<Mutex<AgyWorkspaceCache>> = OnceLock::new();

    let db = root.join("conversations").join(format!("{id}.db"));
    let meta = fs::metadata(&db).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let size = meta.len();

    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some((cached_mtime, cached_size, cached_ws)) = guard.get(&db)
        && *cached_mtime == mtime
        && *cached_size == size
    {
        return cached_ws.clone();
    }

    let read_window = |path: &Path, from_end: bool| -> Option<Vec<u8>> {
        let mut file = File::open(path).ok()?;
        let len = file.metadata().ok()?.len() as usize;
        let to_read = len.min(WINDOW);
        if from_end && len > WINDOW {
            file.seek(SeekFrom::Start((len - WINDOW) as u64)).ok()?;
        }
        let mut buf = vec![0u8; to_read];
        file.read_exact(&mut buf).ok()?;
        Some(buf)
    };

    let wal = root.join("conversations").join(format!("{id}.db-wal"));
    let found = read_window(&db, false)
        .and_then(|buf| parse_agy_db_workspace(&buf, id))
        .or_else(|| read_window(&wal, true).and_then(|buf| parse_agy_db_workspace(&buf, id)))
        .or_else(|| {
            (size as usize > WINDOW)
                .then(|| read_window(&db, true))
                .flatten()
                .and_then(|buf| parse_agy_db_workspace(&buf, id))
        })
        .map(|ws| normalize_path(&ws));

    if let Ok(mut guard) = cache.lock() {
        if guard.len() > 2048 {
            guard.clear();
        }
        guard.insert(db, (mtime, size, found.clone()));
    }
    found
}

fn parse_agy_db_workspace(bytes: &[u8], id: &str) -> Option<String> {
    let mut needle = Vec::with_capacity(id.len() + 1);
    needle.extend_from_slice(id.as_bytes());
    needle.push(b':');
    let mut found = None;
    let mut start = 0;
    while start + needle.len() < bytes.len() {
        let Some(rel) = bytes[start..]
            .windows(needle.len())
            .position(|w| w == needle.as_slice())
        else {
            break;
        };
        let pos = start + rel;
        start = pos + 1;
        let mut i = pos + needle.len();
        let mut len: usize = 0;
        let mut shift = 0u32;
        while i < bytes.len() && shift <= 28 {
            let b = bytes[i];
            i += 1;
            len |= usize::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                break;
            }
            shift += 7;
        }
        if (8..=512).contains(&len)
            && i + len <= bytes.len()
            && let Some(raw) = bytes[i..i + len].strip_prefix(b"file://")
            && let Ok(text) = std::str::from_utf8(raw)
            && !text.contains("/.gemini/antigravity-cli/")
        {
            found = Some(percent_decode_path(text));
        }
    }
    found
}

fn percent_decode_path(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

struct AgyHistoryEntry {
    cwd: String,
    started_at: u64,
    updated_at: u64,
    first_message: Option<String>,
    last_message: Option<String>,
}

fn agy_history_index(path: &Path) -> HashMap<String, AgyHistoryEntry> {
    let mut index = HashMap::<String, AgyHistoryEntry>::new();
    let Ok(text) = fs::read_to_string(path) else {
        return index;
    };
    for value in text.lines().filter_map(parse_line) {
        let Some(id) = value.get("conversationId").and_then(Value::as_str) else {
            continue;
        };
        if id.trim().is_empty() {
            continue;
        }
        let Some(workspace) = value
            .get("workspace")
            .and_then(Value::as_str)
            .map(normalize_path)
        else {
            continue;
        };
        let timestamp = value.get("timestamp").and_then(Value::as_u64).unwrap_or(0);
        let is_slash = value.get("type").and_then(Value::as_str) == Some("slash_command");
        let display = (!is_slash)
            .then(|| value.get("display").and_then(Value::as_str))
            .flatten()
            .and_then(clean_message);
        let entry = index
            .entry(id.to_string())
            .or_insert_with(|| AgyHistoryEntry {
                cwd: workspace.clone(),
                started_at: timestamp,
                updated_at: timestamp,
                first_message: None,
                last_message: None,
            });
        if entry.cwd.is_empty() {
            entry.cwd = workspace;
        }
        if timestamp > 0 && (entry.started_at == 0 || timestamp < entry.started_at) {
            entry.started_at = timestamp;
        }
        if timestamp > entry.updated_at {
            entry.updated_at = timestamp;
        }
        if let Some(message) = display {
            if entry.first_message.is_none() {
                entry.first_message = Some(message.clone());
            }
            entry.last_message = Some(message);
        }
    }
    index
}

fn agy_thread_with_entry(
    path: &Path,
    id: &str,
    updated_at: u64,
    entry: Option<&AgyHistoryEntry>,
) -> Option<NativeThread> {
    let head = read_head(path, HEAD_BYTES);
    let mut started_at = entry.map(|entry| entry.started_at).unwrap_or(0);
    let mut first_message = None;
    let mut last_message = None;
    if let Some(head) = head.as_deref() {
        for value in head.lines().filter_map(parse_line) {
            if let Some(ts) = value
                .get("created_at")
                .and_then(Value::as_str)
                .and_then(parse_timestamp)
                && ts > 0
                && (started_at == 0 || ts < started_at)
            {
                started_at = ts;
            }
            if first_message.is_none() {
                first_message = agy_user_text(&value).and_then(clean_message);
            }
            if let Some(reply) = agy_assistant_text(&value).and_then(clean_message) {
                last_message = Some(reply);
            }
        }
    }
    widening_tail(path, |tail| {
        let mut found = None;
        for value in tail.lines().filter_map(parse_line) {
            if let Some(reply) = agy_assistant_text(&value).and_then(clean_message) {
                found = Some(reply);
            }
        }
        if let Some(reply) = found {
            last_message = Some(reply);
            true
        } else {
            false
        }
    });
    let cwd = entry.map(|entry| entry.cwd.clone()).unwrap_or_default();
    let first_message = first_message.or_else(|| entry.and_then(|e| e.first_message.clone()));
    let last_message = last_message.or_else(|| entry.and_then(|e| e.last_message.clone()));
    if cwd.is_empty() && head.is_none() {
        return None;
    }
    Some(NativeThread {
        id: id.to_string(),
        path: path.to_path_buf(),
        cwd,
        started_at,
        updated_at,
        forked_from: None,
        title: None,
        last_message,
        first_message,
    })
}

fn agy_user_text(value: &Value) -> Option<&str> {
    let raw = (value.get("source").and_then(Value::as_str) == Some("USER_EXPLICIT")
        && value.get("type").and_then(Value::as_str) == Some("USER_INPUT"))
    .then(|| value.get("content").and_then(Value::as_str))
    .flatten()?;
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("<USER_REQUEST>")
        .map(str::trim_start)
        .unwrap_or(trimmed);
    let stripped = stripped
        .strip_suffix("</USER_REQUEST>")
        .map(str::trim_end)
        .unwrap_or(stripped);
    Some(stripped)
}

fn agy_assistant_text(value: &Value) -> Option<&str> {
    (value.get("source").and_then(Value::as_str) == Some("MODEL")
        && value.get("type").and_then(Value::as_str) == Some("PLANNER_RESPONSE"))
    .then(|| value.get("content").and_then(Value::as_str))
    .flatten()
}

fn pi_threads(sessions: &Path, cwd: &str, since: u64) -> Vec<NativeThread> {
    let cwd = normalize_path(cwd);
    let mut slugs = vec![pi_session_slug(&cwd)];
    if let Ok(canonical) = fs::canonicalize(&cwd) {
        let canonical_str = normalize_path(&canonical.to_string_lossy());
        let canonical_slug = pi_session_slug(&canonical_str);
        if !slugs.contains(&canonical_slug) {
            slugs.push(canonical_slug);
        }
    }
    let mut files = Vec::new();
    for slug in slugs {
        files.extend(recent_files(&sessions.join(slug), since));
    }
    files.sort_by_key(|(_, updated_at)| Reverse(*updated_at));
    files.truncate(MAX_SCANNED);
    files
        .into_iter()
        .filter_map(|(path, updated_at)| pi_thread(&path, updated_at))
        .filter(|thread| same_cwd(&thread.cwd, &cwd))
        .collect()
}

/// pi keeps one folder per working directory, named after the path itself: the
/// leading separator dropped, every separator and colon after it turned into a
/// dash, and the whole wrapped in a pair of dashes. Lossy in the same way
/// Claude Code's is, so this only says where to look, and what the transcript
/// says about its own cwd decides.
pub(crate) fn pi_session_slug(cwd: &str) -> String {
    let body: String = cwd
        .strip_prefix(['/', '\\'])
        .unwrap_or(cwd)
        .chars()
        .map(|character| match character {
            '/' | '\\' | ':' => '-',
            other => other,
        })
        .collect();
    format!("--{body}--")
}

/// The name pi was given for a conversation. It is a line of its own that can
/// be written again whenever the name changes, so the last one in the file is
/// the one that describes it now.
pub fn pi_session_name(value: &Value) -> Option<&str> {
    (value.get("type").and_then(Value::as_str) == Some("session_info"))
        .then(|| value.get("name").and_then(Value::as_str))
        .flatten()
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

fn pi_thread(path: &Path, updated_at: u64) -> Option<NativeThread> {
    let head = read_head(path, HEAD_BYTES)?;
    let mut header = head
        .lines()
        .filter_map(parse_line)
        .find(|value| value.get("type").and_then(Value::as_str) == Some("session"));
    // A name given at the start sits in the head of a transcript long enough
    // that the tail no longer reaches it, so both ends are read for one. This
    // one stays on the opening window: a name is written where a name is
    // written, and reading further for it would only find the same one again.
    let mut title = head
        .lines()
        .filter_map(parse_line)
        .filter_map(|value| pi_session_name(&value).and_then(clean_message))
        .next_back();
    // The first thing the person said is normally in the head too: pi writes
    // the opening message before any answer could crowd it out. Normally.
    // Where something larger was written ahead of it - a resumed conversation
    // carried over, a file read in before the person spoke - the opening window
    // holds none of it, and neither the header nor the first words are found by
    // stopping there. See [`HEAD_CEILING`].
    let mut first_message = head
        .lines()
        .filter_map(parse_line)
        .filter_map(|value| pi_user_text(&value).and_then(clean_message))
        .next();
    if header.is_none() || first_message.is_none() {
        scan_head(path, |value| {
            if header.is_none() && value.get("type").and_then(Value::as_str) == Some("session") {
                header = Some(value.clone());
            }
            if first_message.is_none() {
                first_message = pi_user_text(value).and_then(clean_message);
            }
            header.is_some() && first_message.is_some()
        })?;
    }
    let header = header?;
    let id = header.get("id").and_then(Value::as_str)?.to_string();
    let cwd = header
        .get("cwd")
        .and_then(Value::as_str)
        .map(normalize_path)
        .unwrap_or_default();
    let started_at = header
        .get("timestamp")
        .and_then(Value::as_str)
        .and_then(parse_timestamp)
        .unwrap_or(0);
    // pi goes on writing the same file when it reopens one; a transcript here
    // is a fork only when it was asked for as one.
    let forked_from = header
        .get("parentSession")
        .and_then(Value::as_str)
        .map(str::to_string);

    let mut last_message = None;
    widening_tail(path, |text| {
        last_message = None;
        for value in text.lines().filter_map(parse_line) {
            if let Some(named) = pi_session_name(&value).and_then(clean_message) {
                title = Some(named);
            }
            if let Some(said) = pi_agent_text(&value) {
                last_message = Some(said);
            }
        }
        last_message.is_some()
    })?;

    Some(NativeThread {
        id,
        path: path.to_path_buf(),
        cwd,
        started_at,
        updated_at,
        forked_from,
        title,
        last_message,
        first_message,
    })
}

/// What the person themselves said on a transcript line, if that is what it
/// is. pi files tool answers and the agent's own words under distinct roles;
/// the opening is the first genuine user turn, and the machinery a runtime
/// parks under the person's role is not it - see [`is_spoken`].
fn pi_user_text(value: &Value) -> Option<&str> {
    if value.get("type").and_then(Value::as_str) != Some("message") {
        return None;
    }
    let message = value.get("message")?;
    if message.get("role").and_then(Value::as_str) != Some("user") {
        return None;
    }
    message
        .get("content")?
        .as_array()?
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .find(|text| is_spoken(text))
}

/// What the agent itself said on a transcript line. pi files a tool's answer
/// as a message too, under a role of its own, so the role is what tells the
/// two apart; a tool call inside an answer is a block without text.
fn pi_agent_text(value: &Value) -> Option<String> {
    if value.get("type").and_then(Value::as_str) != Some("message") {
        return None;
    }
    let message = value.get("message")?;
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    message
        .get("content")?
        .as_array()?
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .filter_map(clean_message)
        .next_back()
}

/// Everything muxloom wants to know about OpenCode's conversations, as one
/// query OpenCode can answer about itself.
///
/// OpenCode writes no transcript. It keeps its sessions, the messages in them
/// and the parts those are made of as rows in one SQLite store - and beside
/// them, in the same file, the credentials it talks to providers with. So
/// muxloom neither opens that file nor copies it: it asks OpenCode, through the
/// query tool OpenCode publishes for the purpose, and what comes back is the
/// conversation and nothing else.
///
/// Only a number is ever put into the text of the query. The folder a session
/// ran in is what decides which conversation belongs to it, and that comparison
/// is made here rather than in SQL, so no path ever reaches the parser.
///
/// A session with a parent is left out. OpenCode gives a sub-session the id of
/// the conversation that spawned it, and that conversation is the one a person
/// is having; compaction happens in place, on the session's own row, so nothing
/// a muxloom session is doing ever moves to a child.
pub fn opencode_query(limit: usize) -> String {
    let said = |role: &str, order: &str| {
        format!(
            "(select json_extract(p.data, '$.text') from part p \
             join message m on m.id = p.message_id where m.session_id = s.id \
             and json_extract(m.data, '$.role') = '{role}' \
             and json_extract(p.data, '$.type') = 'text' \
             order by p.time_created {order} limit 1)"
        )
    };
    format!(
        "select s.id as id, s.directory as directory, s.title as title, \
         s.time_created as created, s.time_updated as updated, \
         {} as first_text, {} as last_text \
         from session s where s.parent_id is null \
         order by s.time_updated desc limit {limit}",
        said("user", "asc"),
        said("assistant", "desc"),
    )
}

/// The rows in an `opencode db --format json` answer. Anything that is not the
/// array that was asked for - a build too old for the query tool, an error
/// where the answer should be - reads as no rows at all, and the caller falls
/// back to what it can see on the session's screen.
pub fn opencode_rows(stdout: &str) -> Vec<Value> {
    match serde_json::from_str::<Value>(stdout.trim()) {
        Ok(Value::Array(rows)) => rows,
        _ => Vec::new(),
    }
}

/// The name OpenCode has for a conversation, when it is a name at all. Until
/// the model gets round to naming one it is called `New session - <the moment
/// it began>`, which is not something anyone wants to read in a list.
pub fn opencode_title(row: &Value) -> Option<&str> {
    row.get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|title| !title.is_empty() && !title.starts_with("New session - "))
}

fn opencode_threads(cwd: &str, since: u64) -> Vec<NativeThread> {
    let cwd = normalize_path(cwd);
    opencode_snapshot()
        .into_iter()
        .filter(|thread| same_cwd(&thread.cwd, &cwd) && thread.updated_at >= since)
        .collect()
}

/// The last answer OpenCode gave about itself, and how its store stood when it
/// gave it.
///
/// Every session in a folder wants the same answer, and here asking costs a
/// process rather than a read, so one answer serves all of them until the store
/// changes underneath. Whoever finds it stale is the one who asks again, with
/// the rest waiting on the same lock rather than each starting an OpenCode of
/// their own.
static OPENCODE_SNAPSHOT: Mutex<Option<(u64, Vec<NativeThread>)>> = Mutex::new(None);

fn opencode_snapshot() -> Vec<NativeThread> {
    let Some(home) = crate::config::home_dir_option() else {
        return Vec::new();
    };
    let store = opencode_store(&home);
    let stamped = last_written(&store).unwrap_or_default();
    let mut cached = OPENCODE_SNAPSHOT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((taken_at, threads)) = cached.as_ref()
        && *taken_at == stamped
    {
        return threads.clone();
    }
    let threads = opencode_ask(&store);
    *cached = Some((stamped, threads.clone()));
    threads
}

fn opencode_ask(store: &Path) -> Vec<NativeThread> {
    let Ok(answer) = Command::new(opencode_command())
        .args(["db", "--format", "json", &opencode_query(OPENCODE_SCANNED)])
        // A query is not a conversation: nothing here should be able to wait on
        // a terminal that is not there, or write over the daemon's own.
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    opencode_rows(&String::from_utf8_lossy(&answer.stdout))
        .iter()
        .filter_map(|row| opencode_thread(row, store))
        .collect()
}

fn opencode_thread(row: &Value, store: &Path) -> Option<NativeThread> {
    Some(NativeThread {
        id: row.get("id").and_then(Value::as_str)?.to_string(),
        // Every conversation on the machine lives in the one store, so this is
        // what a claim is pinned to: the store changing is what tells a session
        // its conversation may have moved on, and the id is what picks that
        // conversation back out of it.
        path: store.to_path_buf(),
        cwd: row
            .get("directory")
            .and_then(Value::as_str)
            .map(normalize_path)
            .unwrap_or_default(),
        started_at: row.get("created").and_then(Value::as_u64).unwrap_or(0),
        updated_at: row.get("updated").and_then(Value::as_u64).unwrap_or(0),
        // muxloom never asks OpenCode to fork, and a sub-session is left to the
        // conversation that spawned it, so nothing here descends from anything
        // else here.
        forked_from: None,
        title: opencode_title(row).and_then(clean_message),
        last_message: row
            .get("last_text")
            .and_then(Value::as_str)
            .and_then(clean_message),
        first_message: row
            .get("first_text")
            .and_then(Value::as_str)
            // OpenCode keeps a slash command the same way it keeps a sentence
            // under the person's role; only a real sentence can name a
            // conversation's opening.
            .filter(|text| is_spoken(text))
            .and_then(clean_message),
    })
}

/// Which OpenCode to ask. muxloom installs the runtimes it provisions into
/// `~/.local/bin`, which is not on the PATH of every process that ends up here,
/// so that copy is tried first and the PATH is the fallback rather than the
/// other way round.
fn opencode_command() -> PathBuf {
    if let Some(home) = crate::config::home_dir_option() {
        let installed = home.join(".local").join("bin").join("opencode");
        if installed.is_file() {
            return installed;
        }
    }
    PathBuf::from("opencode")
}

/// Where OpenCode keeps its store. Only ever used as a marker for when the
/// store last changed, and as the path a claim is pinned to - what is in it is
/// read by asking OpenCode, never by opening this file.
fn opencode_store(home: &Path) -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| home.join(".local").join("share"))
        .join("opencode")
        .join("opencode.db")
}

/// The `*.jsonl` files in a folder that have grown since `since`, newest
/// first and bounded: a folder holds every conversation ever held there.
fn recent_files(folder: &Path, since: u64) -> Vec<(PathBuf, u64)> {
    let Ok(entries) = fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut files: Vec<(PathBuf, u64)> = entries
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|kind| kind == "jsonl"))
        .filter_map(|entry| {
            let stamped = entry
                .metadata()
                .ok()
                .and_then(|metadata| metadata.modified().ok())
                .and_then(as_epoch_ms)?;
            (stamped >= since).then(|| (entry.path(), stamped))
        })
        .collect();
    files.sort_by_key(|(_, updated_at)| Reverse(*updated_at));
    files.truncate(MAX_SCANNED);
    files
}

fn sub_folders(folder: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(folder) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect()
}

/// When a file was last written to (epoch ms). A session that already knows
/// which transcript is its own asks this before reading it again: a
/// conversation nobody has added to has nothing new to say, and one that has
/// stopped growing under a session that is still talking is no longer the
/// conversation that session is having.
pub fn last_written(path: &Path) -> Option<u64> {
    as_epoch_ms(fs::metadata(path).ok()?.modified().ok()?)
}

fn as_epoch_ms(time: SystemTime) -> Option<u64> {
    let elapsed = time.duration_since(UNIX_EPOCH).ok()?;
    Some(elapsed.as_millis().min(u128::from(u64::MAX)) as u64)
}

/// Read forward from the start of a transcript, a line at a time, until `take`
/// says it has what it came for or [`HEAD_CEILING`] bytes have gone by.
///
/// Lazy on purpose. The alternative - take a fixed slice of the front and parse
/// all of it - pays the same price for every transcript whether the answer was
/// on line one or is not in the file at all, and it cannot be widened without
/// making the common case worse. Here the common case reads one buffer and
/// stops, which leaves room for the uncommon one to keep going.
///
/// Says nothing about what was found; that is for the caller's own state, which
/// `take` writes as it goes. `None` only means the file could not be opened at
/// all - the same thing a short read used to mean, and the one case where a
/// caller has no transcript rather than an unhelpful one.
fn scan_head(path: &Path, mut take: impl FnMut(&Value) -> bool) -> Option<()> {
    let file = File::open(path).ok()?;
    let lines = HeadLines {
        reader: BufReader::new(file.take(HEAD_CEILING)),
        line: Vec::new(),
    };
    for value in lines {
        if take(&value) {
            break;
        }
    }
    Some(())
}

/// The records at the start of a file, parsed one at a time and no further than
/// the reader asks.
struct HeadLines {
    reader: BufReader<io::Take<File>>,
    line: Vec<u8>,
}

impl Iterator for HeadLines {
    type Item = Value;

    fn next(&mut self) -> Option<Value> {
        loop {
            self.line.clear();
            if self.reader.read_until(b'\n', &mut self.line).ok()? == 0 {
                return None;
            }
            // Nothing closed the line and there is no budget left to close it
            // with: the read stopped inside a record, and half a record says
            // nothing. A line that simply ends the file is whole.
            if !self.line.ends_with(b"\n") && self.reader.get_ref().limit() == 0 {
                return None;
            }
            if let Some(value) = parse_line(&String::from_utf8_lossy(&self.line)) {
                return Some(value);
            }
        }
    }
}

/// The end of a transcript, read again over a longer reach each time `scan`
/// says the last look found nothing.
///
/// `scan` is handed a whole window rather than a line because what it is after
/// is the *last* of something, so it has to read to the end of the window to
/// know it. It sees each window from the beginning and is expected to start
/// over on what it collects, the wider window being a better answer to the same
/// question rather than more of the same one.
fn widening_tail(path: &Path, mut scan: impl FnMut(&str) -> bool) -> Option<()> {
    let ceiling = fs::metadata(path).ok()?.len().min(TAIL_CEILING);
    let mut window = TAIL_BYTES;
    loop {
        if scan(&read_tail(path, window)?) || window >= ceiling {
            return Some(());
        }
        window = window.saturating_mul(4).min(ceiling);
    }
}

/// The end of a file as text, minus the line the read landed in the middle of.
fn read_tail(path: &Path, limit: u64) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    let start = length.saturating_sub(limit);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::with_capacity((length - start) as usize);
    file.take(limit).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    if start == 0 {
        return Some(text);
    }
    Some(match text.split_once('\n') {
        Some((_, rest)) => rest.to_string(),
        None => String::new(),
    })
}

/// The start of a file as text, minus the line the read stopped in the middle
/// of.
fn read_head(path: &Path, limit: u64) -> Option<String> {
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(limit)
        .read_to_end(&mut bytes)
        .ok()?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    if (bytes.len() as u64) < limit {
        return Some(text);
    }
    Some(match text.rsplit_once('\n') {
        Some((rest, _)) => rest.to_string(),
        None => String::new(),
    })
}

fn parse_line(line: &str) -> Option<Value> {
    serde_json::from_str(line).ok()
}

pub(crate) fn normalize_path(value: &str) -> String {
    let expanded = if value == "~" {
        crate::config::home_dir_option()
            .map(|home| home.to_string_lossy().into_owned())
            .unwrap_or_else(|| value.to_string())
    } else if let Some(rest) = value.strip_prefix("~/") {
        crate::config::home_dir_option()
            .map(|home| home.join(rest).to_string_lossy().into_owned())
            .unwrap_or_else(|| value.to_string())
    } else {
        value.to_string()
    };
    let trimmed = expanded.trim_end_matches('/');
    if trimmed.is_empty() && expanded.starts_with('/') {
        "/".into()
    } else {
        trimmed.to_string()
    }
}

fn same_cwd(left: &str, right: &str) -> bool {
    let left = normalize_path(left);
    let right = normalize_path(right);
    if left == right {
        return true;
    }
    if let (Ok(left_real), Ok(right_real)) = (fs::canonicalize(&left), fs::canonicalize(&right)) {
        return left_real == right_real;
    }
    false
}

fn clean_message(value: &str) -> Option<String> {
    let flattened: String = value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_MESSAGE_CHARS)
        .collect();
    (!flattened.is_empty()).then_some(flattened)
}

/// An ISO 8601 stamp as epoch milliseconds. Both CLIs write
/// `2026-08-19T03:48:05.620Z`; an offset is accepted because nothing promises
/// they always will.
fn parse_timestamp(value: &str) -> Option<u64> {
    let year: i64 = value.get(0..4)?.parse().ok()?;
    let month: i64 = value.get(5..7)?.parse().ok()?;
    let day: i64 = value.get(8..10)?.parse().ok()?;
    let hour: i64 = value.get(11..13)?.parse().ok()?;
    let minute: i64 = value.get(14..16)?.parse().ok()?;
    let second: i64 = value.get(17..19)?.parse().ok()?;
    let mut rest = value.get(19..)?;

    let mut millis = 0;
    if let Some(fraction) = rest.strip_prefix('.') {
        let digits: String = fraction
            .chars()
            .take_while(|character| character.is_ascii_digit())
            .collect();
        rest = &fraction[digits.len()..];
        let thousandths: String = digits.chars().chain("000".chars()).take(3).collect();
        millis = thousandths.parse().unwrap_or(0);
    }

    let mut offset_minutes = 0;
    if let Some(sign) = rest.chars().next()
        && matches!(sign, '+' | '-')
    {
        let hours: i64 = rest.get(1..3)?.parse().ok()?;
        let minutes: i64 = rest.get(4..6).unwrap_or("00").parse().unwrap_or(0);
        offset_minutes = (hours * 60 + minutes) * if sign == '-' { -1 } else { 1 };
    }

    let seconds = days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second
        - offset_minutes * 60;
    let stamped = seconds * 1_000 + millis;
    (stamped >= 0).then_some(stamped as u64)
}

/// Epoch milliseconds written the way the runtimes that keep transcripts write
/// a time. The inverse of [`parse_timestamp`], for the one runtime that records
/// a number where the others record a date: a resume candidate carries its
/// stamp as text, is sorted as text and is shown as text, so OpenCode's has to
/// arrive in the same form as everyone else's.
pub fn iso_timestamp(epoch_ms: u64) -> String {
    let seconds = (epoch_ms / 1_000) as i64;
    let millis = epoch_ms % 1_000;
    let (year, month, day) = civil_from_days(seconds.div_euclid(86_400));
    let time = seconds.rem_euclid(86_400);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        time / 3_600,
        (time % 3_600) / 60,
        time % 60
    )
}

/// The calendar date `days` after 1970-01-01: the inverse of
/// [`days_from_civil`], and the other half of the same algorithm.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let months = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * months + 2) / 5 + 1;
    let month = if months < 10 { months + 3 } else { months - 9 };
    (year_of_era + era * 400 + i64::from(month <= 2), month, day)
}

/// Days between 1970-01-01 and a calendar date, by Howard Hinnant's civil
/// algorithm. muxloom carries no date library and needs this in exactly one
/// place: putting a transcript's own stamp on the same scale as a session's.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A transcript read again is read against the history of the profile it
    /// lives in, not the user's own.
    #[test]
    fn an_agy_transcript_names_the_data_folder_it_lives_in() {
        let root = Path::new("/state/profiles/work/.gemini/antigravity-cli");
        let transcript = root.join("brain/conv-1/.system_generated/logs/transcript.jsonl");
        assert_eq!(agy_root_of(&transcript, "conv-1").as_deref(), Some(root));
        assert_eq!(agy_root_of(&transcript, "conv-2"), None);
        assert_eq!(
            agy_root_of(Path::new("/tmp/transcript.jsonl"), "conv-1"),
            None
        );
    }

    /// The same conversation copied into two profiles is listed once, as the
    /// copy written last.
    #[test]
    fn a_conversation_in_two_profiles_is_listed_once_as_its_newest_copy() {
        let base = std::env::temp_dir().join(format!(
            "muxloom-agy-profiles-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let write = |home: &Path, message: &str| {
            let data = home.join(".gemini/antigravity-cli");
            let logs = data.join("brain/conv-1/.system_generated/logs");
            fs::create_dir_all(&logs).unwrap();
            fs::write(logs.join("transcript.jsonl"), "").unwrap();
            fs::write(
                data.join("history.jsonl"),
                format!(
                    "{{\"display\":\"{message}\",\"conversationId\":\"conv-1\",\"workspace\":\"/work\",\"timestamp\":1}}\n"
                ),
            )
            .unwrap();
        };
        let home = base.join("home");
        write(&home, "old");
        std::thread::sleep(Duration::from_millis(20));
        let store = crate::profiles::ProfileStore::new(base.join("profiles"), home.clone());
        fs::create_dir_all(base.join("profiles/work")).unwrap();
        write(&base.join("profiles/work"), "new");
        let mut threads = Vec::new();
        for (_, profile_home) in store.homes() {
            threads.extend(agy_threads(
                &profile_home.join(".gemini/antigravity-cli"),
                "/work",
                0,
            ));
        }
        assert_eq!(threads.len(), 2, "each profile holds a copy");
        let newest = threads
            .iter()
            .max_by_key(|thread| thread.updated_at)
            .unwrap();
        assert_eq!(store.profile_of(&newest.path).as_deref(), Some("work"));
        fs::remove_dir_all(base).unwrap();
    }

    fn json(line: &str) -> Value {
        serde_json::from_str(line).expect("valid json")
    }

    /// Every rejected line here was taken off this machine, out of the
    /// transcripts of conversations actually held in it. The caveat opened a
    /// quarter of them.
    #[test]
    fn what_a_runtime_files_under_the_persons_name_is_not_the_person_talking() {
        for filed in [
            "<local-command-caveat>Caveat: The messages below were generated by the user while running local commands...</local-command-caveat>",
            "<command-name>/model</command-name> <command-message>model</command-message>",
            "<local-command-stdout>Set model to Opus 5 and saved it as your default</local-command-stdout>",
            "<environment_context> cwd: /work </environment_context>",
            "<system-reminder>the plan file exists</system-reminder>",
            "<bash-input>export HTTPS_PROXY=http://127.0.0.1:32722</bash-input>",
            "<task-notification> <task-id>begg5x4yf</task-id> </task-notification>",
            "[Request interrupted by user]",
            "[Request interrupted by user for tool use]",
            "[Image: original 2584x1190, displayed at 2000x921]",
            "Caveat: The messages below were generated by the user while running local commands.",
            "This session is being continued from a previous conversation that ran out of context.",
            "   ",
        ] {
            assert!(!is_spoken(filed), "machinery read as speech: {filed}");
        }

        for said in [
            "recap和文件名现在乱七八糟的，先修这个问题",
            "把本地的修改整理一下，打v0.4.7, commit&push吧",
            "Create a file called probe.txt containing the word hi, using the Write tool.",
            // An envelope around what another agent said still carries what it
            // said, and the bracket closes long before the end.
            "[muxloom] Message from claude \"Muxloom Agent接口\" on G3HMWLJP7: the pump is live",
            // The caveat is pinned in front of a message, not written instead
            // of one; a person who mentions it is still talking.
            "why does every session end up called Caveat: The messages below...?",
        ] {
            assert!(is_spoken(said), "speech read as machinery: {said}");
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "muxloom-native-{name}-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn thread(id: &str, started_at: u64) -> NativeThread {
        NativeThread {
            id: id.into(),
            path: PathBuf::from(format!("/tmp/{id}.jsonl")),
            cwd: "/work".into(),
            started_at,
            updated_at: started_at,
            forked_from: None,
            title: None,
            last_message: None,
            first_message: None,
        }
    }

    #[test]
    fn the_current_title_line_is_recognized_and_the_empty_one_ignored() {
        assert_eq!(
            claude_ai_title(&json(
                r#"{"type":"ai-title","aiTitle":" 优化触摸屏滑动体验 ","sessionId":"x"}"#
            )),
            Some("优化触摸屏滑动体验")
        );
        assert_eq!(
            claude_ai_title(&json(r#"{"type":"ai-title","aiTitle":"","sessionId":"x"}"#)),
            None
        );
        // A line that merely carries the field is not the title line.
        assert_eq!(
            claude_ai_title(&json(r#"{"type":"user","aiTitle":"not this"}"#)),
            None
        );
    }

    #[test]
    fn older_transcripts_still_give_up_their_title() {
        assert_eq!(
            claude_legacy_title(&json(r#"{"type":"summary","summary":"Ship the fix"}"#)),
            Some("Ship the fix")
        );
        assert_eq!(
            claude_legacy_title(&json(r#"{"customTitle":"Named by hand"}"#)),
            Some("Named by hand")
        );
        assert_eq!(claude_legacy_title(&json(r#"{"type":"user"}"#)), None);
    }

    #[test]
    fn an_iso_stamp_lands_on_the_same_scale_as_a_session() {
        assert_eq!(parse_timestamp("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_timestamp("2026-08-19T03:48:05.620Z"),
            Some(1_787_111_285_620)
        );
        // Same instant, written from a machine that keeps local time.
        assert_eq!(
            parse_timestamp("2026-08-19T11:48:05.620+08:00"),
            parse_timestamp("2026-08-19T03:48:05.620Z")
        );
        assert_eq!(parse_timestamp("not a time"), None);
        assert_eq!(parse_timestamp(""), None);
    }

    #[test]
    fn a_folder_of_claude_transcripts_gives_up_its_names_and_last_answers() {
        let root = scratch("claude");
        let projects = root.join("projects");
        let folder = projects.join(claude_project_slug("/work/Terminal"));
        fs::create_dir_all(&folder).unwrap();
        fs::write(
            folder.join("aaa.jsonl"),
            concat!(
                r#"{"type":"mode","sessionId":"aaa"}"#, "\n",
                r#"{"type":"user","sessionId":"aaa","cwd":"/work/Terminal","timestamp":"2026-08-19T03:48:05.620Z"}"#, "\n",
                // Claude files a caveat - and a command echo - under the
                // person's role ahead of what they actually said.
                r#"{"type":"user","sessionId":"aaa","timestamp":"2026-08-19T03:48:06.100Z","message":{"content":[{"type":"text","text":"<local-command-caveat>Caveat: The messages below were generated by an AI.</local-command-caveat>"},{"type":"text","text":"Fix the recap first, it is unreadable."}]}}"#, "\n",
                r#"{"type":"ai-title","aiTitle":"first guess at a name","sessionId":"aaa"}"#, "\n",
                r#"{"type":"assistant","sessionId":"aaa","message":{"content":[{"type":"text","text":"An early answer."}]}}"#, "\n",
                r#"{"type":"ai-title","aiTitle":"what it is really about","sessionId":"aaa"}"#, "\n",
                r#"{"type":"assistant","isSidechain":true,"sessionId":"aaa","message":{"content":[{"type":"text","text":"A subagent reporting back."}]}}"#, "\n",
                r#"{"type":"assistant","sessionId":"aaa","message":{"content":[{"type":"tool_use","name":"Read"},{"type":"text","text":"The keeper spawn is what fails."}]}}"#, "\n",
            ),
        )
        .unwrap();
        // A conversation held in a folder whose name happens to slug the same
        // way. Only what the transcript says about itself can tell them apart.
        fs::write(
            folder.join("bbb.jsonl"),
            concat!(
                r#"{"type":"user","sessionId":"bbb","cwd":"/work-Terminal","timestamp":"2026-08-19T03:50:00.000Z"}"#, "\n",
                r#"{"type":"assistant","sessionId":"bbb","message":{"content":[{"type":"text","text":"Somewhere else entirely."}]}}"#, "\n",
            ),
        )
        .unwrap();

        let threads = claude_threads(&projects, "/work/Terminal/", 0);
        assert_eq!(threads.len(), 1, "{threads:?}");
        let found = &threads[0];
        assert_eq!(found.id, "aaa");
        assert_eq!(found.cwd, "/work/Terminal");
        assert_eq!(found.title.as_deref(), Some("what it is really about"));
        assert_eq!(
            found.first_message.as_deref(),
            Some("Fix the recap first, it is unreadable.")
        );
        assert_eq!(
            found.last_message.as_deref(),
            Some("The keeper spawn is what fails.")
        );
        assert_eq!(
            found.started_at,
            parse_timestamp("2026-08-19T03:48:05.620Z").unwrap()
        );
        assert!(found.updated_at > 0);

        // Nothing has been written since the scan's floor.
        assert!(claude_threads(&projects, "/work/Terminal", u64::MAX - 1).is_empty());
        fs::remove_dir_all(&root).ok();
    }

    /// Four kilobytes of a runtime writing about itself. A handful of these is
    /// all it takes to push a conversation outside a fixed window - which is
    /// what real transcripts do, at both ends and routinely.
    fn machinery(seq: usize) -> String {
        format!(
            r#"{{"type":"attachment","sessionId":"aaa","attachment":{{"seq":{seq},"content":"{}"}}}}"#,
            "x".repeat(4096)
        )
    }

    #[test]
    fn a_late_first_sentence_and_a_buried_last_answer_are_both_still_read() {
        let root = scratch("claude-buried");
        let projects = root.join("projects");
        let folder = projects.join(claude_project_slug("/work/Terminal"));
        fs::create_dir_all(&folder).unwrap();

        let mut transcript = String::new();
        transcript.push_str(
            r#"{"type":"mode","sessionId":"aaa","cwd":"/work/Terminal","timestamp":"2026-08-19T03:48:05.620Z"}"#,
        );
        transcript.push('\n');
        // Everything the runtime read into the conversation before the person
        // got a word in.
        for seq in 0..20 {
            transcript.push_str(&machinery(seq));
            transcript.push('\n');
        }
        transcript.push_str(
            r#"{"type":"user","sessionId":"aaa","message":{"content":"Fix the recap first, it is unreadable."}}"#,
        );
        transcript.push('\n');
        transcript.push_str(
            r#"{"type":"ai-title","aiTitle":"what it is really about","sessionId":"aaa"}"#,
        );
        transcript.push('\n');
        transcript.push_str(
            r#"{"type":"assistant","sessionId":"aaa","message":{"content":[{"type":"text","text":"The keeper spawn is what fails."}]}}"#,
        );
        transcript.push('\n');
        // And everything it wrote after the last thing it said out loud.
        for seq in 20..90 {
            transcript.push_str(&machinery(seq));
            transcript.push('\n');
        }

        // The fixture is only a test of anything while it really does bury
        // both ends past the window the first look takes.
        let opening = transcript.find("Fix the recap first").unwrap() as u64;
        assert!(
            opening > HEAD_BYTES,
            "the first sentence is not buried: {opening}"
        );
        let answer = (transcript.len() - transcript.rfind("The keeper spawn").unwrap()) as u64;
        assert!(
            answer > TAIL_BYTES,
            "the last answer is not buried: {answer}"
        );
        fs::write(folder.join("aaa.jsonl"), &transcript).unwrap();

        let threads = claude_threads(&projects, "/work/Terminal", 0);
        assert_eq!(threads.len(), 1, "{threads:?}");
        assert_eq!(
            threads[0].first_message.as_deref(),
            Some("Fix the recap first, it is unreadable.")
        );
        assert_eq!(
            threads[0].last_message.as_deref(),
            Some("The keeper spawn is what fails.")
        );
        assert_eq!(threads[0].title.as_deref(), Some("what it is really about"));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn one_line_wider_than_the_opening_window_does_not_blank_the_whole_head() {
        let root = scratch("claude-wide-line");
        let projects = root.join("projects");
        let folder = projects.join(claude_project_slug("/work/Terminal"));
        fs::create_dir_all(&folder).unwrap();

        // A single record larger than the window a fixed read takes. Cut in the
        // middle of it, a reader has no whole line at all - and used to
        // conclude from that that the transcript said nothing about itself.
        let mut transcript = format!(
            r#"{{"type":"attachment","sessionId":"ccc","attachment":{{"content":"{}"}}}}"#,
            "x".repeat(HEAD_BYTES as usize + 4096)
        );
        transcript.push('\n');
        transcript.push_str(
            r#"{"type":"user","sessionId":"ccc","cwd":"/work/Terminal","timestamp":"2026-08-19T03:48:05.620Z","message":{"content":"The one thing that was actually said."}}"#,
        );
        transcript.push('\n');
        transcript.push_str(
            r#"{"type":"assistant","sessionId":"ccc","message":{"content":[{"type":"text","text":"And the answer to it."}]}}"#,
        );
        transcript.push('\n');
        fs::write(folder.join("ccc.jsonl"), &transcript).unwrap();

        let threads = claude_threads(&projects, "/work/Terminal", 0);
        assert_eq!(threads.len(), 1, "{threads:?}");
        assert_eq!(
            threads[0].first_message.as_deref(),
            Some("The one thing that was actually said.")
        );
        // The end of a transcript carries its id and its cwd, so those survived
        // a blank head. When it began is only ever said at the start.
        assert_eq!(
            threads[0].started_at,
            parse_timestamp("2026-08-19T03:48:05.620Z").unwrap()
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_rollout_that_thought_before_it_listened_still_gives_up_its_opening() {
        let root = scratch("codex-buried");
        let day = root.join("sessions").join("2026").join("08").join("19");
        fs::create_dir_all(&day).unwrap();

        let mut rollout = String::from(
            r#"{"type":"session_meta","payload":{"id":"one","cwd":"/work","timestamp":"2026-08-19T04:00:00.000Z"}}"#,
        );
        rollout.push('\n');
        for seq in 0..20 {
            rollout.push_str(&format!(
                r#"{{"type":"event_msg","payload":{{"type":"agent_reasoning","seq":{seq},"text":"{}"}}}}"#,
                "x".repeat(4096)
            ));
            rollout.push('\n');
        }
        rollout.push_str(
            r#"{"type":"event_msg","payload":{"type":"user_message","message":"Chase the flaky keeper spawn, then the tests."}}"#,
        );
        rollout.push('\n');
        rollout.push_str(
            r#"{"type":"event_msg","payload":{"type":"agent_message","message":"The first thing it said."}}"#,
        );
        rollout.push('\n');
        let opening = rollout.find("Chase the flaky").unwrap() as u64;
        assert!(
            opening > HEAD_BYTES,
            "the first sentence is not buried: {opening}"
        );
        fs::write(day.join("rollout-2026-08-19T04-00-00-one.jsonl"), &rollout).unwrap();

        let threads = codex_threads(&root, "/work", 0);
        assert_eq!(threads.len(), 1, "{threads:?}");
        assert_eq!(
            threads[0].first_message.as_deref(),
            Some("Chase the flaky keeper spawn, then the tests.")
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_pi_session_read_into_before_it_was_asked_still_gives_up_its_opening() {
        let root = scratch("pi-buried");
        let sessions = root.join("sessions");
        let folder = sessions.join(pi_session_slug("/work/Terminal"));
        fs::create_dir_all(&folder).unwrap();

        let mut transcript = String::from(
            r#"{"type":"session","version":3,"id":"aaa","timestamp":"2026-08-25T06:59:08.453Z","cwd":"/work/Terminal"}"#,
        );
        transcript.push('\n');
        for seq in 0..20 {
            transcript.push_str(&format!(
                r#"{{"type":"message","id":"t{seq}","message":{{"role":"toolResult","content":[{{"type":"text","text":"{}"}}]}}}}"#,
                "x".repeat(4096)
            ));
            transcript.push('\n');
        }
        transcript.push_str(
            r#"{"type":"message","id":"u1","message":{"role":"user","content":[{"type":"text","text":"What is the star of the show here?"}]}}"#,
        );
        transcript.push('\n');
        transcript.push_str(
            r#"{"type":"message","id":"a1","message":{"role":"assistant","content":[{"type":"text","text":"The keeper spawn is what fails."}]}}"#,
        );
        transcript.push('\n');
        let opening = transcript.find("What is the star").unwrap() as u64;
        assert!(
            opening > HEAD_BYTES,
            "the first sentence is not buried: {opening}"
        );
        fs::write(
            folder.join("2026-08-25T06-59-08-453Z_aaa.jsonl"),
            &transcript,
        )
        .unwrap();

        let threads = pi_threads(&sessions, "/work/Terminal", 0);
        assert_eq!(threads.len(), 1, "{threads:?}");
        assert_eq!(
            threads[0].first_message.as_deref(),
            Some("What is the star of the show here?")
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_folder_of_pi_sessions_gives_up_its_names_forks_and_last_answers() {
        let root = scratch("pi");
        let sessions = root.join("sessions");
        let folder = sessions.join(pi_session_slug("/Users/me/Works/Terminal"));
        assert_eq!(
            folder.file_name().unwrap().to_str().unwrap(),
            "--Users-me-Works-Terminal--"
        );
        fs::create_dir_all(&folder).unwrap();
        fs::write(
            folder.join("2026-08-25T06-59-08-453Z_aaa.jsonl"),
            concat!(
                r#"{"type":"session","version":3,"id":"aaa","timestamp":"2026-08-25T06:59:08.453Z","cwd":"/Users/me/Works/Terminal","parentSession":"older"}"#, "\n",
                r#"{"type":"model_change","id":"m1","parentId":null,"timestamp":"2026-08-25T06:59:08.456Z","provider":"anthropic","modelId":"claude-opus-4-8"}"#, "\n",
                r#"{"type":"session_info","id":"n1","parentId":"m1","timestamp":"2026-08-25T06:59:20.000Z","name":"first guess at a name"}"#, "\n",
                r#"{"type":"message","id":"u1","parentId":"n1","timestamp":"2026-08-25T06:59:30.000Z","message":{"role":"user","content":[{"type":"text","text":"What's the star?"}]}}"#, "\n",
                r#"{"type":"message","id":"a1","parentId":"u1","timestamp":"2026-08-25T06:59:31.000Z","message":{"role":"assistant","content":[{"type":"text","text":"An early answer."}]}}"#, "\n",
                r#"{"type":"session_info","id":"n2","parentId":"a1","timestamp":"2026-08-25T07:00:00.000Z","name":"what it is really about"}"#, "\n",
                r#"{"type":"message","id":"t1","parentId":"n2","timestamp":"2026-08-25T07:00:01.000Z","message":{"role":"toolResult","content":[{"type":"text","text":"total 98729032"}]}}"#, "\n",
                r#"{"type":"message","id":"a2","parentId":"t1","timestamp":"2026-08-25T07:00:02.000Z","message":{"role":"assistant","content":[{"type":"text","text":"The keeper spawn is what fails."},{"type":"toolCall","id":"c1","name":"bash"}]}}"#, "\n",
            ),
        )
        .unwrap();
        // Another folder slugs to this same name; only what the transcript says
        // about its own cwd tells them apart.
        fs::write(
            folder.join("2026-08-25T07-02-08-614Z_bbb.jsonl"),
            concat!(
                r#"{"type":"session","version":3,"id":"bbb","timestamp":"2026-08-25T07:02:08.614Z","cwd":"/Users/me/Works-Terminal"}"#, "\n",
                r#"{"type":"message","id":"a1","parentId":null,"timestamp":"2026-08-25T07:02:09.000Z","message":{"role":"assistant","content":[{"type":"text","text":"Somewhere else entirely."}]}}"#, "\n",
            ),
        )
        .unwrap();

        let threads = pi_threads(&sessions, "/Users/me/Works/Terminal/", 0);
        assert_eq!(threads.len(), 1, "{threads:?}");
        let found = &threads[0];
        // pi keeps the person's own words under a user role, and only those:
        // the opening line is the first one.
        assert_eq!(found.first_message.as_deref(), Some("What's the star?"));
        assert_eq!(found.id, "aaa");
        assert_eq!(found.cwd, "/Users/me/Works/Terminal");
        assert_eq!(found.title.as_deref(), Some("what it is really about"));
        assert_eq!(found.forked_from.as_deref(), Some("older"));
        assert_eq!(
            found.last_message.as_deref(),
            Some("The keeper spawn is what fails."),
            "a tool's answer is not the agent speaking"
        );
        assert_eq!(
            found.started_at,
            parse_timestamp("2026-08-25T06:59:08.453Z").unwrap()
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn what_opencode_is_asked_carries_no_path_and_no_sub_session() {
        let query = opencode_query(200);
        assert!(query.ends_with("limit 200"), "{query}");
        assert!(query.contains("s.parent_id is null"), "{query}");
        // The one thing muxloom puts in the text of a query is a number. A
        // folder is compared against what came back, never asked about, so
        // there is nothing here for a path to be mistaken for.
        assert!(!query.contains('/'), "a path reached the query: {query}");
        assert_eq!(query.matches('\'').count() % 2, 0, "unbalanced quotes");
    }

    #[test]
    fn an_answer_opencode_could_not_give_reads_as_no_conversations() {
        assert!(opencode_rows("[]").is_empty());
        assert!(opencode_rows("").is_empty());
        // A build too old for the query tool, or one that failed the query.
        assert!(opencode_rows("error: unknown command 'db'").is_empty());
        assert!(opencode_rows(r#"{"id":"ses_one"}"#).is_empty());
        assert_eq!(opencode_rows(r#"[{"id":"ses_one"}]"#).len(), 1);
    }

    #[test]
    fn a_conversation_opencode_has_not_named_yet_is_not_named() {
        let named = json(r#"{"title":"  chase the flaky keeper  "}"#);
        assert_eq!(opencode_title(&named), Some("chase the flaky keeper"));
        // What it calls one until the model gets round to it.
        let unnamed = json(r#"{"title":"New session - 2026-08-25T12:03:21.726Z"}"#);
        assert_eq!(opencode_title(&unnamed), None);
        assert_eq!(opencode_title(&json(r#"{"title":""}"#)), None);
        assert_eq!(opencode_title(&json("{}")), None);
    }

    #[test]
    fn a_row_of_opencodes_answer_is_a_conversation_pinned_to_its_store() {
        let store = PathBuf::from("/home/me/.local/share/opencode/opencode.db");
        let rows = opencode_rows(
            r#"[
              {"id":"ses_one","directory":"/work/Terminal/","title":"what it is really about",
               "created":1787659401726,"updated":1787659402199,
               "first_text":"What's the star?","last_text":"The keeper spawn is what fails."},
              {"id":"ses_two","directory":"/work/Terminal",
               "title":"New session - 2026-08-25T12:03:21.726Z",
               "created":1787659401726,"updated":1787659402199,
               "first_text":null,"last_text":null},
              {"id":"ses_three","directory":"/work/Terminal",
               "title":"New session - 2026-08-25T12:04:00.000Z",
               "created":1787659401726,"updated":1787659402199,
               "first_text":"/model sonnet","last_text":null}
             ]"#,
        );
        let first = opencode_thread(&rows[0], &store).unwrap();
        assert_eq!(first.id, "ses_one");
        assert_eq!(first.cwd, "/work/Terminal");
        assert_eq!(first.path, store);
        assert_eq!(first.started_at, 1_787_659_401_726);
        assert_eq!(first.updated_at, 1_787_659_402_199);
        assert_eq!(first.title.as_deref(), Some("what it is really about"));
        assert_eq!(first.first_message.as_deref(), Some("What's the star?"));
        assert_eq!(
            first.last_message.as_deref(),
            Some("The keeper spawn is what fails.")
        );
        // Nothing here descends from anything else here: a sub-session was
        // never asked for.
        assert_eq!(first.forked_from, None);

        let second = opencode_thread(&rows[1], &store).unwrap();
        assert_eq!(second.title, None);
        assert_eq!(second.first_message, None);
        assert_eq!(second.last_message, None);
        // OpenCode files a slash command under the person's role too; it is
        // machinery wearing the person's name, and never a conversation's
        // opening line.
        let third = opencode_thread(&rows[2], &store).unwrap();
        assert_eq!(third.first_message, None);

        assert_eq!(
            opencode_thread(&json(r#"{"directory":"/work"}"#), &store),
            None
        );
    }

    #[test]
    fn a_time_written_as_a_number_reads_as_the_date_everyone_else_writes() {
        assert_eq!(iso_timestamp(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_timestamp(1_787_111_285_620), "2026-08-19T03:48:05.620Z");
        // Whatever it is written from, it has to come back the same.
        for stamped in [
            1_u64,
            951_782_400_000,   // 2000-02-29, the leap day a century rule keeps
            1_787_659_402_199, // what OpenCode recorded on this machine
            4_102_444_800_000, // 2100-01-01, the leap day a century rule drops
        ] {
            assert_eq!(
                parse_timestamp(&iso_timestamp(stamped)),
                Some(stamped),
                "{stamped} did not survive being written out"
            );
        }
        // And it sorts as text the way the number sorts, which is what a
        // resume list and a "has this moved on?" check both rely on.
        assert!(iso_timestamp(999) < iso_timestamp(1_000));
    }

    #[test]
    fn a_transcript_read_from_the_middle_of_a_line_still_reads() {
        let root = scratch("truncated");
        let path = root.join("ccc.jsonl");
        let filler = "x".repeat(4_000);
        fs::write(
            &path,
            format!(
                concat!(
                    r#"{{"type":"user","sessionId":"ccc","cwd":"/work","timestamp":"2026-08-19T03:48:05.620Z","note":"{filler}"}}"#,
                    "\n",
                    r#"{{"type":"assistant","sessionId":"ccc","message":{{"content":[{{"type":"text","text":"The tail is all that is read."}}]}}}}"#,
                    "\n"
                ),
                filler = filler
            ),
        )
        .unwrap();
        // Small enough that the read starts inside the first line.
        let tail = read_tail(&path, 512).unwrap();
        assert!(!tail.contains("xxxx"), "the partial line survived: {tail}");
        let found = claude_thread(&path, 1).unwrap();
        assert_eq!(
            found.last_message.as_deref(),
            Some("The tail is all that is read.")
        );
        fs::remove_dir_all(&root).ok();
    }

    /// A resume picker lists the folder's own conversations, however many
    /// other folders have been busier since. Codex files rollouts by the day
    /// they began, so a conversation resumed yesterday sits in a folder from
    /// months ago; it is found by when it was written, not where it is filed.
    #[test]
    fn a_folder_s_codex_conversations_are_listed_whatever_else_was_busy() {
        let root = scratch("codex-resumable");
        let old_day = root.join("sessions/2026/01/05");
        let new_day = root.join("sessions/2026/10/25");
        fs::create_dir_all(&old_day).unwrap();
        fs::create_dir_all(&new_day).unwrap();
        let rollout = |day: &Path, id: &str, cwd: &str, written: u64| {
            let path = day.join(format!("rollout-{id}.jsonl"));
            fs::write(
                &path,
                format!(
                    "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{id}\",\"cwd\":\"{cwd}\",\
                     \"timestamp\":\"2026-01-05T00:00:00.000Z\"}}}}\n"
                ),
            )
            .unwrap();
            let when = UNIX_EPOCH + Duration::from_secs(written);
            File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(when)
                .unwrap();
        };
        // Begun in January, written to again most recently of all.
        rollout(&old_day, "revived", "/work", 2_000_000_000);
        rollout(&old_day, "january", "/work", 1_700_000_000);
        // Busier, newer, and somebody else's.
        for n in 0..10 {
            rollout(
                &new_day,
                &format!("elsewhere-{n}"),
                "/other",
                1_900_000_000 + n,
            );
        }
        let ids: Vec<String> = codex_resumable(&root, "/work/", 5)
            .into_iter()
            .map(|thread| thread.id)
            .collect();
        assert_eq!(ids, ["revived", "january"]);
        // And the bound is the bound.
        assert_eq!(codex_resumable(&root, "/other", 3).len(), 3);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_folder_of_codex_rollouts_gives_up_its_names_forks_and_last_answers() {
        let root = scratch("codex");
        let day = root.join("sessions").join("2026").join("08").join("19");
        fs::create_dir_all(&day).unwrap();
        fs::write(
            root.join("session_index.jsonl"),
            concat!(
                r#"{"id":"one","thread_name":"chase the flaky keeper","updated_at":"2026-08-19T04:00:00Z"}"#, "\n",
                r#"{"id":"two","thread_name":"chase the flaky keeper (2)","updated_at":"2026-08-19T05:00:00Z"}"#, "\n",
            ),
        )
        .unwrap();
        fs::write(
            day.join("rollout-2026-08-19T11-48-05-one.jsonl"),
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-08-19T03:48:05.620Z","payload":{"id":"one","cwd":"/work","timestamp":"2026-08-19T03:48:05.620Z"}}"#, "\n",
                r#"{"type":"event_msg","payload":{"type":"user_message","message":"Chase the flaky keeper spawn, then the tests."}}"#, "\n",
                r#"{"type":"event_msg","payload":{"type":"agent_message","message":"The first thing it said."}}"#, "\n",
            ),
        )
        .unwrap();
        fs::write(
            day.join("rollout-2026-08-19T12-00-00-two.jsonl"),
            concat!(
                r#"{"type":"session_meta","payload":{"id":"two","cwd":"/work","timestamp":"2026-08-19T04:00:00.000Z","forked_from_id":"one"}}"#, "\n",
                // Environment context arrives wearing a user type; it is not
                // the person speaking, and never the conversation's opening.
                r#"{"type":"event_msg","payload":{"type":"user","message":"<environment_context>cwd=/work</environment_context>"}}"#, "\n",
                r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"not the user_message event"}]}}"#, "\n",
                r#"{"type":"event_msg","payload":{"type":"agent_reasoning","text":"thinking out loud"}}"#, "\n",
                r#"{"type":"event_msg","payload":{"type":"agent_message","message":"Picked up where it left off."}}"#, "\n",
            ),
        )
        .unwrap();
        // A subagent's rollout belongs to the thread that spawned it.
        fs::write(
            day.join("rollout-2026-08-19T12-05-00-helper.jsonl"),
            concat!(
                r#"{"type":"session_meta","payload":{"id":"helper","cwd":"/work","timestamp":"2026-08-19T04:05:00.000Z","source":{"subagent":{"parent":"two"}}}}"#, "\n",
            ),
        )
        .unwrap();

        let mut threads = codex_threads(&root, "/work", 0);
        threads.sort_by(|left, right| left.id.cmp(&right.id));
        assert_eq!(
            threads
                .iter()
                .map(|thread| thread.id.as_str())
                .collect::<Vec<_>>(),
            ["one", "two"]
        );
        assert_eq!(threads[0].title.as_deref(), Some("chase the flaky keeper"));
        assert_eq!(
            threads[0].first_message.as_deref(),
            Some("Chase the flaky keeper spawn, then the tests.")
        );
        assert_eq!(
            threads[0].last_message.as_deref(),
            Some("The first thing it said.")
        );
        // What "two" kept were environment lines wearing a user type; its
        // opening stays unknown rather than a machine's sentence.
        assert_eq!(threads[1].first_message, None);
        assert_eq!(threads[1].forked_from.as_deref(), Some("one"));
        assert_eq!(
            threads[1].last_message.as_deref(),
            Some("Picked up where it left off.")
        );
        assert_eq!(
            threads[1].title.as_deref(),
            Some("chase the flaky keeper (2)")
        );
        assert_eq!(reread(AgentKind::Terminal, &threads[1].path, "two"), None);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_launch_told_to_resume_says_which_thread_it_means() {
        assert_eq!(
            resume_seed(AgentKind::Claude, &["--resume".into(), "aaa".into()]),
            Some("aaa".into())
        );
        assert_eq!(
            resume_seed(
                AgentKind::Codex,
                &["--foo".into(), "resume".into(), "one".into()]
            ),
            Some("one".into())
        );
        assert_eq!(
            resume_seed(AgentKind::Pi, &["--session".into(), "aaa".into()]),
            Some("aaa".into())
        );
        assert_eq!(
            resume_seed(AgentKind::Pi, &["--session=aaa".into()]),
            Some("aaa".into())
        );
        assert_eq!(
            resume_seed(AgentKind::OpenCode, &["--session".into(), "ses_one".into()]),
            Some("ses_one".into())
        );
        assert_eq!(resume_seed(AgentKind::Claude, &["--resume".into()]), None);
        assert_eq!(
            resume_seed(AgentKind::Claude, &["--resume".into(), String::new()]),
            None
        );
        assert_eq!(resume_seed(AgentKind::Pi, &["--session=".into()]), None);
        assert_eq!(
            resume_seed(AgentKind::Terminal, &["resume".into(), "one".into()]),
            None
        );
    }

    #[test]
    fn sessions_in_one_folder_each_get_their_own_thread() {
        let sessions = [
            SessionFacts {
                created_at: 500_000,
                ..Default::default()
            },
            SessionFacts {
                created_at: 560_000,
                ..Default::default()
            },
            SessionFacts {
                created_at: 620_000,
                ..Default::default()
            },
        ];
        // Listed newest first, as a scan returns them.
        let threads = [
            thread("third", 621_000),
            thread("second", 561_000),
            thread("first", 501_000),
            // Held here long before muxloom launched anything: somebody else's.
            thread("stranger", 1_000),
        ];
        assert_eq!(
            assign_threads(&sessions, &threads),
            [Some(2), Some(1), Some(0)]
        );
    }

    #[test]
    fn two_agents_started_seconds_apart_do_not_swap_conversations() {
        let sessions = [
            SessionFacts {
                created_at: 500_000,
                ..Default::default()
            },
            SessionFacts {
                created_at: 510_000,
                ..Default::default()
            },
        ];
        // Both transcripts fall inside the slack of both launches; only which
        // one appeared closest to which launch tells them apart.
        let threads = [thread("earlier", 502_000), thread("later", 512_000)];
        assert_eq!(assign_threads(&sessions, &threads), [Some(0), Some(1)]);
    }

    /// One transcript's first words as the matcher sees them.
    fn thread_opening(id: &str, started_at: u64, said: Option<&str>) -> NativeThread {
        NativeThread {
            first_message: said.map(str::to_string),
            ..thread(id, started_at)
        }
    }

    #[test]
    fn the_two_accounts_of_an_opening_line_agree_by_their_words() {
        let prompt = "fix the WeChat quote rendering";
        assert_eq!(
            first_text_agreement(Some(prompt), Some(prompt)),
            FirstText::Match
        );
        // A delivered envelope wraps the same sentence in other words; the
        // sentence being whole inside it is what agreement means.
        assert_eq!(
            first_text_agreement(
                Some(prompt),
                Some(
                    "[muxloom] Message from a coordinator: fix the WeChat quote rendering. Reply with the tool."
                ),
            ),
            FirstText::Match
        );
        // The two accounts are written by different hands: a newline here,
        // trailing whitespace there, is the same sentence.
        assert_eq!(
            first_text_agreement(Some("fix  the\nWeChat quote"), Some(prompt)),
            FirstText::Match
        );
        // Absence says nothing, and so does a word or two: "yes do it" and
        // "no do it" are real openings but tell nothing about which of two
        // transcripts heard them.
        assert_eq!(first_text_agreement(None, Some(prompt)), FirstText::Unknown);
        assert_eq!(
            first_text_agreement(Some("yes do it"), Some(prompt)),
            FirstText::Unknown
        );
        // Two whole sentences that are not each other's words: one of these
        // conversations is somebody else's.
        assert_eq!(
            first_text_agreement(Some("the render task assignment is yours"), Some(prompt)),
            FirstText::Contradict
        );
    }

    #[test]
    fn crossed_siblings_trade_back_the_right_threads_by_their_first_words() {
        // The reported bug, exactly: two agents launched seconds apart in one
        // folder, each matched by timing to the other's transcript - and every
        // message they send out then carries the sibling's name, because the
        // claim's title is what the dashboards show. Each transcript's first
        // words are the other's ask; content undoes what timing crossed.
        let mut quote =
            thread_opening("quote-fix", 502_000, Some("fix the WeChat quote rendering"));
        quote.title = Some("WeChat quote fix".into());
        let mut render = thread_opening(
            "render-fix",
            512_000,
            Some("the render task assignment is yours"),
        );
        render.title = Some("Render-fix task assignment".into());
        let sessions = [
            SessionFacts {
                created_at: 500_000,
                claimed: Some("render-fix".into()),
                first_prompt: Some("fix the WeChat quote rendering".into()),
                ..Default::default()
            },
            SessionFacts {
                created_at: 510_000,
                claimed: Some("quote-fix".into()),
                first_prompt: Some("the render task assignment is yours".into()),
                ..Default::default()
            },
        ];
        // Listed newest first, the order that fed the crossing, so the fix is
        // shown to hold in reversed order too.
        assert_eq!(
            assign_threads(&sessions, &[render.clone(), quote.clone()]),
            [Some(1), Some(0)]
        );
    }

    #[test]
    fn an_inherited_claim_yields_to_the_session_that_can_show_the_thread_is_its_own() {
        // Found on this machine: a session adopted from an earlier daemon was
        // listed under another agent's title and recap - the survey it was
        // shown as running appeared nowhere in its own capture - while the
        // session actually writing that conversation was matched to nothing
        // and fell back to reading its screen. Adoption disarms the recorder,
        // so the adopted session has no first prompt, so nothing it holds can
        // ever be contradicted and the crossing was permanent.
        let survey = thread_opening("survey", 900_000, Some("survey the arm datasets"));
        let adopted = SessionFacts {
            created_at: 100_000,
            claimed: Some("survey".into()),
            // Adopted: this daemon never heard it open.
            first_prompt: None,
            ..Default::default()
        };
        let writing_it = SessionFacts {
            created_at: 890_000,
            claimed: None,
            first_prompt: Some("survey the arm datasets".into()),
            ..Default::default()
        };
        assert_eq!(
            assign_threads(
                &[adopted.clone(), writing_it.clone()],
                std::slice::from_ref(&survey)
            ),
            [None, Some(0)],
            "the session that can show the words are its own gets the thread, and the one that \
             cannot gets nothing rather than somebody else's name"
        );
        // Order must not decide it.
        assert_eq!(
            assign_threads(
                &[writing_it, adopted.clone()],
                std::slice::from_ref(&survey)
            ),
            [Some(0), None]
        );

        // With nobody proving anything, the inherited claim still stands:
        // this loosens lock-in for proof alone, not for doubt.
        let stranger = SessionFacts {
            created_at: 890_000,
            claimed: None,
            first_prompt: Some("something else entirely".into()),
            ..Default::default()
        };
        assert_eq!(
            assign_threads(&[adopted.clone(), stranger], std::slice::from_ref(&survey)),
            [Some(0), None]
        );
        assert_eq!(assign_threads(&[adopted], &[survey]), [Some(0)]);
    }

    #[test]
    fn a_contradicted_claim_stands_when_nothing_proves_ownership() {
        // One transcript, and its opening is not what this session's recorder
        // heard - a prompt delivered as a CLI argument never passes the
        // recorder intact, so its account can be the mistaken one. With no
        // other thread to go to and nobody proving this one is theirs, the
        // doubt does not move the claim: a session is worth more than a
        // suspicion, and the alternative is two sessions with nothing.
        let transcript = thread_opening(
            "only-here",
            100,
            Some("a prompt the daemon never heard typed"),
        );
        let sessions = [SessionFacts {
            created_at: 90,
            claimed: Some("only-here".into()),
            first_prompt: Some("a prompt recorded from somewhere else".into()),
            ..Default::default()
        }];
        assert_eq!(assign_threads(&sessions, &[transcript]), [Some(0)]);
    }

    #[test]
    fn first_words_separate_what_reversed_timing_would_cross() {
        // Timing alone crosses these two pairs on purpose: each transcript's
        // own stamp is nearer the sibling's launch than its own - which is
        // exactly what happens when one CLI flushes its header late. The
        // first words hold each session to its own conversation, and the
        // third thread - started closest of all, but opened as a stranger's
        // conversation - is left to its real owner.
        let mut late = thread_opening("late-mine", 525_000, Some("fix the WeChat quote rendering"));
        late.title = Some("WeChat quote fix".into());
        let mut early = thread_opening(
            "early-theirs",
            512_000,
            Some("the render task assignment is yours"),
        );
        early.title = Some("Render-fix task assignment".into());
        let stranger = thread_opening(
            "stranger",
            509_000,
            Some("a conversation muxloom did not start"),
        );
        let sessions = [
            SessionFacts {
                created_at: 500_000,
                first_prompt: Some("fix the WeChat quote rendering".into()),
                ..Default::default()
            },
            SessionFacts {
                created_at: 510_000,
                first_prompt: Some("the render task assignment is yours".into()),
                ..Default::default()
            },
        ];
        assert_eq!(
            assign_threads(&sessions, &[stranger, early, late]),
            [Some(2), Some(1)]
        );
    }

    #[test]
    fn a_late_transcript_finds_its_session_without_disturbing_the_early_one() {
        // The late-appearing thread: one session holds its transcript from an
        // earlier round; the second transcript turns up only now, stamped
        // closer to the first session's launch than to its own. Content
        // claims it for its real owner; the early session does not move.
        let mut mine = thread_opening("early", 2_000, Some("fix the WeChat quote rendering"));
        mine.title = Some("WeChat quote fix".into());
        let mut theirs = thread_opening("late", 8_000, Some("the render task assignment is yours"));
        theirs.title = Some("Render-fix task assignment".into());
        let sessions = [
            SessionFacts {
                created_at: 1_000,
                claimed: Some("early".into()),
                first_prompt: Some("fix the WeChat quote rendering".into()),
                ..Default::default()
            },
            SessionFacts {
                created_at: 7_000,
                first_prompt: Some("the render task assignment is yours".into()),
                ..Default::default()
            },
        ];
        assert_eq!(
            assign_threads(&sessions, &[theirs, mine]),
            [Some(1), Some(0)]
        );
    }

    #[test]
    fn a_session_keeps_its_thread_when_a_sibling_starts_beside_it() {
        let threads = [thread("first", 2_000), thread("second", 61_000)];
        let sessions = [
            SessionFacts {
                created_at: 1_000,
                claimed: Some("first".into()),
                ..Default::default()
            },
            SessionFacts {
                created_at: 60_000,
                ..Default::default()
            },
        ];
        assert_eq!(assign_threads(&sessions, &threads), [Some(0), Some(1)]);
    }

    #[test]
    fn a_launch_that_resumed_follows_the_fork_its_cli_made() {
        let mut fork = thread("fork", 60_000);
        fork.forked_from = Some("origin".into());
        let mut refork = thread("refork", 90_000);
        refork.forked_from = Some("fork".into());
        let threads = [thread("origin", 10), fork, refork];
        let sessions = [SessionFacts {
            created_at: 59_000,
            seed: Some("origin".into()),
            ..Default::default()
        }];
        assert_eq!(assign_threads(&sessions, &threads), [Some(2)]);
    }

    #[test]
    fn a_session_that_started_over_moves_to_the_thread_it_started() {
        let threads = [thread("before", 1_000), thread("after", 500_000)];
        let sessions = [SessionFacts {
            created_at: 1_000,
            abandoned: vec!["before".into()],
            claimed: Some("before".into()),
            ..Default::default()
        }];
        assert_eq!(assign_threads(&sessions, &threads), [Some(1)]);
    }

    #[test]
    fn a_session_with_nothing_to_read_is_left_alone() {
        let sessions = [SessionFacts {
            created_at: 500_000,
            ..Default::default()
        }];
        assert_eq!(assign_threads(&sessions, &[thread("older", 1_000)]), [None]);
        assert_eq!(assign_threads(&sessions, &[]), [None]);
    }

    #[test]
    fn agy_resume_seed_parses_all_flag_forms() {
        let args = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            resume_seed(AgentKind::Agy, &args(&["--resume", "conv-1"])).as_deref(),
            Some("conv-1")
        );
        assert_eq!(
            resume_seed(AgentKind::Agy, &args(&["--conversation=conv-2"])).as_deref(),
            Some("conv-2")
        );
        assert_eq!(
            resume_seed(AgentKind::Agy, &args(&["-r", "conv-3"])).as_deref(),
            Some("conv-3")
        );
    }

    #[test]
    fn agy_threads_discovers_conversations_for_workspace() {
        let root = std::env::temp_dir().join(format!("muxloom-agy-threads-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let logs = root
            .join("brain")
            .join("conv-99")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs).unwrap();
        fs::write(
            root.join("history.jsonl"),
            "{\"display\":\"add agy support\",\"timestamp\":1700000005000,\"workspace\":\"/work/repo\",\"conversationId\":\"conv-99\"}\n",
        )
        .unwrap();
        fs::write(
            logs.join("transcript.jsonl"),
            "{\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"created_at\":\"2026-01-01T00:00:00Z\",\"content\":\"add agy support\"}\n\
             {\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-01-01T00:00:05Z\",\"content\":\"Added Agy support.\"}\n",
        )
        .unwrap();

        let threads = agy_threads(&root, "/work/repo", 1);
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].id, "conv-99");
        assert_eq!(threads[0].first_message.as_deref(), Some("add agy support"));
        assert_eq!(
            threads[0].last_message.as_deref(),
            Some("Added Agy support.")
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn agy_threads_discovers_prompt_interactive_subagents_and_strips_user_request_wrapper() {
        let root = std::env::temp_dir().join(format!(
            "muxloom-agy-subagent-threads-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let cid = "91df6072-291a-438e-a570-a9223fe230ac";
        let logs = root
            .join("brain")
            .join(cid)
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs).unwrap();
        fs::create_dir_all(root.join("conversations")).unwrap();

        // Simulate `conversations/<cid>.db` containing `<cid>:<varint>file:///work/lean4kernel`
        // with NO entry in `history.jsonl` (just like `agy --prompt-interactive` subagents).
        let uri = b"file:///work/lean4kernel";
        let mut db_bytes = Vec::new();
        db_bytes.extend_from_slice(b"SQLite format 3\0padding...");
        db_bytes.extend_from_slice(cid.as_bytes());
        db_bytes.push(b':');
        db_bytes.push(uri.len() as u8);
        db_bytes.extend_from_slice(uri);
        db_bytes.extend_from_slice(b"default-cli-project");
        fs::write(
            root.join("conversations").join(format!("{cid}.db")),
            db_bytes,
        )
        .unwrap();
        fs::write(
            logs.join("transcript.jsonl"),
            "{\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"created_at\":\"2026-12-12T12:58:45Z\",\"content\":\"<USER_REQUEST>\\nYou are the Track 1 AxLean agent\\n</USER_REQUEST>\"}\n\
             {\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-12-12T12:59:00Z\",\"content\":\"Done.\"}\n",
        )
        .unwrap();

        let threads = agy_threads(&root, "/work/lean4kernel", 1);
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].id, cid);
        assert_eq!(
            threads[0].first_message.as_deref(),
            Some("You are the Track 1 AxLean agent")
        );
        assert_eq!(threads[0].last_message.as_deref(), Some("Done."));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn seeded_session_never_steals_sibling_thread_by_timing_or_old_fork() {
        let mut old_fork = thread("fork-old", 100_000);
        old_fork.forked_from = Some("seed-1".into());
        let sibling_new = thread("fresh-sibling", 500_050);

        let sessions = [
            SessionFacts {
                created_at: 500_000,
                seed: Some("seed-1".into()),
                ..Default::default()
            },
            SessionFacts {
                created_at: 500_100,
                ..Default::default()
            },
        ];
        // The seeded session must neither claim an old fork predating its launch
        // nor fall back to timing and steal its sibling's brand-new thread.
        assert_eq!(
            assign_threads(&sessions, &[old_fork, sibling_new]),
            [None, Some(1)]
        );
    }

    #[test]
    fn resume_seed_handles_codex_post_resume_flags_and_short_flags() {
        let args = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            resume_seed(AgentKind::Codex, &args(&["resume", "--yolo", "0199-codex"])).as_deref(),
            Some("0199-codex")
        );
        assert_eq!(
            resume_seed(
                AgentKind::Codex,
                &args(&["resume", "--model", "o3", "--full-auto", "0199-codex-2"])
            )
            .as_deref(),
            Some("0199-codex-2")
        );
        assert_eq!(
            resume_seed(AgentKind::Claude, &args(&["-r", "claude-short"])).as_deref(),
            Some("claude-short")
        );
        assert_eq!(
            resume_seed(AgentKind::OpenCode, &args(&["-s", "ses_short"])).as_deref(),
            Some("ses_short")
        );
        assert_eq!(normalize_path("///"), "/");
    }

    #[test]
    fn codex_threads_finds_resumed_rollout_in_older_day_folder() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "muxloom-codex-old-day-{}-{nonce}",
            std::process::id()
        ));
        let day = root.join("sessions").join("2025").join("01").join("02");
        fs::create_dir_all(&day).unwrap();
        let rollout = day.join("rollout-2025-01-02-abc.jsonl");
        fs::write(
            &rollout,
            "{\"timestamp\":\"2025-01-02T00:00:00Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"codex-old-1\",\"cwd\":\"/work/repo\",\"timestamp\":\"2025-01-02T00:00:00Z\"}}\n",
        )
        .unwrap();
        // Make the day folder's mtime far older than `since`, while the file
        // itself has a recent mtime (the exact state after resuming an older rollout).
        #[cfg(unix)]
        {
            let status = Command::new("touch")
                .args(["-t", "202501020000"])
                .arg(&day)
                .status()
                .unwrap();
            assert!(status.success());
        }
        let since = last_written(&rollout).unwrap().saturating_sub(5_000);

        let threads = codex_threads(&root, "/work/repo", since);
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].id, "codex-old-1");
        let _ = fs::remove_dir_all(&root);
    }
}
