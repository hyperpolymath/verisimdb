// SPDX-License-Identifier: MPL-2.0
// SPDX-FileCopyrightText: 2026 Jonathan D.A. Jewell (hyperpolymath) <j.d.a.jewell@open.ac.uk>

//! Load panic-attack scan results (`verisimdb-data/scans/*.json`) as octads,
//! one per repository, each keyed by the repository's chora `:repo-uuid`.
//!
//! A repository name is resolved to its id in this order:
//!
//! 1. a row in the chora registry (`chora-registry` `worker/data/repos.json`),
//!    which is authoritative;
//! 2. a registry archive entry that lists the name as a former name
//!    (`worker/data/archive.json`); the id is the archive entry's, and the
//!    source is still the registry;
//! 3. only when the registry has no row: the repository's own
//!    `<repo>_chora.deed`, read from a directory the caller fills (see
//!    `scripts/scan-load/fetch-chora-deeds.sh`), and only a `#uuid"…"`
//!    literal;
//! 4. otherwise the repository is loaded as `unmapped`, with the reason.
//!
//! No id is ever derived or invented here: a deed that carries a `#u8`
//! name literal instead of a minted `#uuid` stays unmapped, and says so.
//!
//! [`plan_scans`] does all the file input (synchronously); [`send_planned`]
//! only talks to the server.  `src/bin/verisim-load-scans.rs` runs both.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

use crate::schema::{
    is_chora_uuid, is_octad_key, ChoraRef, ChoraSource, ChoraUuid, OctadKey, OctadWrite,
    ProvenanceWrite, RepoLabel, RepoRef, UserMetadata,
};

/// The semantic type every scan octad carries.
pub const SCAN_TYPE: &str = "verisim:RepoHealthScan";

/// How a repository's id was found, or why it was not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    /// A registry row under this name.
    Registry,
    /// A registry archive entry that lists this name as a former one.
    RegistryFormerName {
        /// The former `owner/name` that matched.
        former: String,
        /// The entry's current name.
        current: String,
    },
    /// The repository's own deed (the registry has no row).
    Deed {
        /// The deed file read.
        path: PathBuf,
    },
    /// No id: loaded as `unmapped`.
    Unmapped {
        /// Why.
        reason: String,
    },
}

impl Resolution {
    /// A short class name for counting.
    pub fn class(&self) -> &'static str {
        match self {
            Resolution::Registry => "registry",
            Resolution::RegistryFormerName { .. } => "registry-former-name",
            Resolution::Deed { .. } => "repo-deed",
            Resolution::Unmapped { .. } => "unmapped",
        }
    }
}

#[derive(Debug, Deserialize)]
struct RegistryRow {
    name: String,
    uuid: String,
}

#[derive(Debug, Deserialize)]
struct ArchiveEntry {
    name: String,
    uuid: String,
    #[serde(default)]
    former: Vec<FormerName>,
}

#[derive(Debug, Deserialize)]
struct FormerName {
    github: String,
}

/// The chora registry, as served by chora-registry's worker data.
#[derive(Debug, Default)]
pub struct Registry {
    by_name: BTreeMap<String, String>,
    by_former: BTreeMap<String, (String, String, String)>,
}

impl Registry {
    /// Read `repos.json` and, optionally, `archive.json`.
    pub fn from_json(repos: &str, archive: Option<&str>) -> Result<Self, String> {
        let rows: Vec<RegistryRow> =
            serde_json::from_str(repos).map_err(|e| format!("registry repos.json: {e}"))?;
        let mut by_name = BTreeMap::new();
        for row in rows {
            if let Some(previous) = by_name.insert(row.name.clone(), row.uuid.clone()) {
                if previous != row.uuid {
                    return Err(format!(
                        "registry repos.json: name `{}` has two ids ({previous}, {})",
                        row.name, row.uuid
                    ));
                }
            }
        }
        let mut by_former = BTreeMap::new();
        if let Some(text) = archive {
            let entries: Vec<ArchiveEntry> =
                serde_json::from_str(text).map_err(|e| format!("registry archive.json: {e}"))?;
            for entry in entries {
                for f in entry.former {
                    let short = f.github.rsplit('/').next().unwrap_or(&f.github).to_string();
                    by_former.insert(short, (entry.uuid.clone(), f.github, entry.name.clone()));
                }
            }
        }
        Ok(Self { by_name, by_former })
    }

    /// Number of registry rows.
    pub fn len(&self) -> usize {
        self.by_name.len()
    }

    /// Whether the registry has no rows.
    pub fn is_empty(&self) -> bool {
        self.by_name.is_empty()
    }
}

/// What a deed's header says about the repository's id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeedId {
    /// A `#uuid"…"` literal in canonical form.
    Uuid(String),
    /// Anything else, with the reason it is not an id.
    NotAnId(String),
}

/// Read the `:repo-uuid` of a deed's text.  Comments (`;` to end of line,
/// outside strings) are ignored.  Exactly one `:repo-uuid` must appear.
pub fn deed_repo_uuid(text: &str) -> DeedId {
    let tokens = deed_tokens(text);
    let positions: Vec<usize> = tokens
        .iter()
        .enumerate()
        .filter(|(_, t)| t.as_str() == ":repo-uuid")
        .map(|(i, _)| i)
        .collect();
    let at = match positions.as_slice() {
        [] => return DeedId::NotAnId("the deed has no :repo-uuid".to_string()),
        [one] => *one,
        _ => return DeedId::NotAnId("the deed gives :repo-uuid more than once".to_string()),
    };
    let Some(value) = tokens.get(at + 1) else {
        return DeedId::NotAnId(":repo-uuid has no value".to_string());
    };
    let literal = |prefix: &str| {
        value
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_prefix('"'))
            .and_then(|rest| rest.strip_suffix('"'))
            .map(str::to_string)
    };
    if let Some(u) = literal("#uuid") {
        if is_chora_uuid(&u) {
            return DeedId::Uuid(u);
        }
        return DeedId::NotAnId(format!("#uuid literal `{u}` is not a canonical uuid"));
    }
    if literal("#u8").is_some() {
        return DeedId::NotAnId(
            "the deed carries a #u8 name literal, not a minted #uuid; no id is derived here"
                .to_string(),
        );
    }
    if literal("#u5").is_some() {
        return DeedId::NotAnId(
            "the deed carries a legacy #u5 literal (an error under CHORA-SPEC 7.1)".to_string(),
        );
    }
    DeedId::NotAnId(format!(":repo-uuid value `{value}` is not a uuid literal"))
}

/// Split deed text into tokens: parentheses, strings (kept with any `#…`
/// prefix glued on), and bare atoms.  Comments are dropped.
fn deed_tokens(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    let flush = |current: &mut String, tokens: &mut Vec<String>| {
        if !current.is_empty() {
            tokens.push(std::mem::take(current));
        }
    };
    while let Some(c) = chars.next() {
        match c {
            ';' => {
                flush(&mut current, &mut tokens);
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
            }
            '"' => {
                current.push('"');
                while let Some(c) = chars.next() {
                    current.push(c);
                    if c == '\\' {
                        if let Some(next) = chars.next() {
                            current.push(next);
                        }
                    } else if c == '"' {
                        break;
                    }
                }
                flush(&mut current, &mut tokens);
            }
            '(' | ')' => {
                flush(&mut current, &mut tokens);
                tokens.push(c.to_string());
            }
            c if c.is_whitespace() => flush(&mut current, &mut tokens),
            c => current.push(c),
        }
    }
    flush(&mut current, &mut tokens);
    tokens
}

/// Resolve a repository name to its chora id.
pub fn resolve(label: &str, registry: &Registry, deeds: Option<&Path>) -> (ChoraRef, Resolution) {
    let mapped = |uuid: &str, source: ChoraSource| {
        ChoraUuid::try_from(uuid.to_string())
            .ok()
            .map(|uuid| ChoraRef::Mapped { uuid, source })
    };
    if let Some(uuid) = registry.by_name.get(label) {
        return match mapped(uuid, ChoraSource::ChoraRegistry) {
            Some(chora) => (chora, Resolution::Registry),
            None => (
                ChoraRef::Unmapped,
                Resolution::Unmapped {
                    reason: format!("registry row uuid `{uuid}` is not canonical"),
                },
            ),
        };
    }
    if let Some((uuid, former, current)) = registry.by_former.get(label) {
        if let Some(chora) = mapped(uuid, ChoraSource::ChoraRegistry) {
            return (
                chora,
                Resolution::RegistryFormerName {
                    former: former.clone(),
                    current: current.clone(),
                },
            );
        }
    }
    let Some(dir) = deeds else {
        return (
            ChoraRef::Unmapped,
            Resolution::Unmapped {
                reason: "no registry row; no deed directory given".to_string(),
            },
        );
    };
    let path = dir.join(format!("{label}_chora.deed"));
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(_) => {
            return (
                ChoraRef::Unmapped,
                Resolution::Unmapped {
                    reason: "no registry row; no repo deed found".to_string(),
                },
            )
        }
    };
    match deed_repo_uuid(&text) {
        DeedId::Uuid(uuid) => match mapped(&uuid, ChoraSource::RepoDeed) {
            Some(chora) => (chora, Resolution::Deed { path }),
            None => (
                ChoraRef::Unmapped,
                Resolution::Unmapped {
                    reason: format!("deed uuid `{uuid}` is not canonical"),
                },
            ),
        },
        DeedId::NotAnId(reason) => (
            ChoraRef::Unmapped,
            Resolution::Unmapped {
                reason: format!("no registry row; {reason}"),
            },
        ),
    }
}

/// The octad key for a repository's scan octad: `repo-health-<uuid>` when
/// mapped, `repo-health-unmapped-<escaped name>` when not, so a second load
/// updates the same octad.  The key is VeriSim's; it is never the
/// repository's id.
///
/// The escape keeps letters, digits and `-`, and writes every other byte as
/// `_` and two lower-case hex digits (`.` is `_2e`, `_` is `_5f`), so two
/// names never share a key.  `None` (the key would pass 128 characters)
/// lets the server mint one.
pub fn scan_octad_key(label: &str, chora: &ChoraRef) -> Option<OctadKey> {
    let key = match chora {
        ChoraRef::Mapped { uuid, .. } => format!("repo-health-{}", uuid.as_str()),
        ChoraRef::Unmapped => {
            let mut key = String::from("repo-health-unmapped-");
            for b in label.bytes() {
                if b.is_ascii_alphanumeric() || b == b'-' {
                    key.push(char::from(b));
                } else {
                    key.push_str(&format!("_{b:02x}"));
                }
            }
            key
        }
    };
    if is_octad_key(&key) {
        OctadKey::try_from(key).ok()
    } else {
        None
    }
}

/// Severity counts of a scan's weak points.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SeverityCounts {
    /// Critical.
    pub critical: u64,
    /// High.
    pub high: u64,
    /// Medium.
    pub medium: u64,
    /// Low.
    pub low: u64,
    /// Any other severity value.
    pub other: u64,
}

/// Build the octad write for one scan file.
///
/// `source` is how the provenance event names the file (for example
/// `verisimdb-data@730f93f/scans/panll.json`).
pub fn scan_to_write(
    label: &str,
    scan: &Value,
    chora: ChoraRef,
    source: &str,
) -> Result<OctadWrite, String> {
    let label_ref = RepoLabel::try_from(label.to_string())?;
    let mut metadata = BTreeMap::new();
    let mut lines = Vec::new();

    match scan.get("weak_points") {
        Some(Value::Array(points)) => {
            let mut counts = SeverityCounts::default();
            for p in points {
                let severity = p.get("severity").and_then(Value::as_str).unwrap_or("");
                match severity.to_ascii_lowercase().as_str() {
                    "critical" => counts.critical += 1,
                    "high" => counts.high += 1,
                    "medium" => counts.medium += 1,
                    "low" => counts.low += 1,
                    _ => counts.other += 1,
                }
                let category = p.get("category").and_then(Value::as_str).unwrap_or("?");
                let location = p
                    .get("location")
                    .or_else(|| p.get("file"))
                    .and_then(Value::as_str)
                    .unwrap_or("?");
                lines.push(format!("{category} {severity} {location}"));
            }
            metadata.insert("scan.weak_points".to_string(), points.len().to_string());
            metadata.insert("scan.critical".to_string(), counts.critical.to_string());
            metadata.insert("scan.high".to_string(), counts.high.to_string());
            metadata.insert("scan.medium".to_string(), counts.medium.to_string());
            metadata.insert("scan.low".to_string(), counts.low.to_string());
            if counts.other > 0 {
                metadata.insert("scan.other".to_string(), counts.other.to_string());
            }
        }
        // Absent or null is not zero: say so instead of counting nothing.
        _ => {
            metadata.insert(
                "scan.weak_points".to_string(),
                "absent in the scan file".to_string(),
            );
        }
    }
    for (key, field) in [
        ("scan.schema_version", "schema_version"),
        ("scan.language", "language"),
    ] {
        if let Some(v) = scan.get(field).and_then(Value::as_str) {
            metadata.insert(key.to_string(), v.to_string());
        }
    }

    let id = scan_octad_key(label, &chora);
    Ok(OctadWrite {
        id,
        repo: Some(RepoRef {
            label: label_ref,
            chora,
        }),
        title: Some(label.to_string()),
        body: Some(lines.join("\n")),
        types: Some(vec![SCAN_TYPE.to_string()]),
        provenance: Some(ProvenanceWrite {
            event_type: "imported".to_string(),
            actor: "verisim-load-scans".to_string(),
            source: Some(source.to_string()),
            description: "panic-attack scan result".to_string(),
        }),
        metadata: Some(UserMetadata::new(metadata)?),
        ..OctadWrite::default()
    })
}

/// What to load, and where to.
#[derive(Debug)]
pub struct LoadOptions {
    /// The API base, for example `http://127.0.0.1:8080/api/v1`.
    pub server: String,
    /// The directory of `<repo>.json` scan files.
    pub scans: PathBuf,
    /// The chora registry.
    pub registry: Registry,
    /// The directory of fallback `<repo>_chora.deed` files, if any.
    pub deeds: Option<PathBuf>,
    /// How provenance names the scans, before `/<repo>.json`
    /// (for example `verisimdb-data@730f93f/scans`).
    pub source_prefix: String,
}

/// The outcome for one scan file.
#[derive(Debug, Clone)]
pub struct LoadedRow {
    /// The repository name (the file stem).
    pub label: String,
    /// The octad it was written to, when it was.
    pub octad_id: Option<String>,
    /// The id, or `unmapped`.
    pub chora: String,
    /// How the id was found ([`Resolution::class`]).
    pub class: &'static str,
    /// The detail: the former name, the deed read, or the unmapped reason.
    pub detail: String,
    /// `created`, `updated`, `skipped` (another scan holds the same id) or
    /// `failed`.
    pub status: &'static str,
    /// Why it failed, when it did.
    pub error: Option<String>,
}

impl LoadedRow {
    /// The row as one JSON object (the loader's report line).
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "label": self.label,
            "octad_id": self.octad_id,
            "chora": self.chora,
            "source": self.class,
            "detail": self.detail,
            "status": self.status,
            "error": self.error,
        })
    }
}

/// Every scan file's outcome, in file-name order.
#[derive(Debug, Default)]
pub struct LoadReport {
    /// One row per file.
    pub rows: Vec<LoadedRow>,
}

impl LoadReport {
    /// Count rows by a key.
    pub fn count_by<F: Fn(&LoadedRow) -> String>(&self, key: F) -> BTreeMap<String, usize> {
        let mut out = BTreeMap::new();
        for row in &self.rows {
            *out.entry(key(row)).or_insert(0) += 1;
        }
        out
    }

    fn loaded(row: &LoadedRow) -> bool {
        row.status == "created" || row.status == "updated"
    }

    /// Octads loaded whose repository has an id.
    pub fn mapped(&self) -> usize {
        self.rows
            .iter()
            .filter(|r| Self::loaded(r) && r.class != "unmapped")
            .count()
    }

    /// Octads loaded whose repository has no id.
    pub fn unmapped(&self) -> usize {
        self.rows
            .iter()
            .filter(|r| Self::loaded(r) && r.class == "unmapped")
            .count()
    }

    /// Scans not loaded because another scan holds the same id.
    pub fn skipped(&self) -> usize {
        self.rows.iter().filter(|r| r.status == "skipped").count()
    }

    /// Rows that were not loaded.
    pub fn failed(&self) -> usize {
        self.rows.iter().filter(|r| r.status == "failed").count()
    }
}

/// One scan file, read and resolved, ready to send.
#[derive(Debug, Clone)]
pub struct PlannedScan {
    /// The row as it will be reported.  `status` is `failed` until sent,
    /// or already final (`skipped`, or `failed` with the reason).
    pub row: LoadedRow,
    /// The key and JSON body to send, when there is one to send.
    pub write: Option<(Option<OctadKey>, String)>,
}

/// Read and resolve every `*.json` in `opts.scans`, without touching the
/// server.  This is all the file input the loader does; it is synchronous
/// on purpose, and [`send_planned`] only does network I/O.
///
/// When two scans resolve to one chora id (one repository scanned under two
/// names), only the [`identity_winners`] scan is planned and the other is
/// `skipped`.  A file that is not a JSON object is planned as failed.
pub fn plan_scans(opts: &LoadOptions) -> Result<Vec<PlannedScan>, String> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(&opts.scans)
        .map_err(|e| format!("{}: {e}", opts.scans.display()))?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && p.extension().is_some_and(|x| x == "json"))
        .collect();
    files.sort();

    let resolved: Vec<(PathBuf, String, ChoraRef, Resolution)> = files
        .into_iter()
        .map(|path| {
            let label = path
                .file_stem()
                .and_then(std::ffi::OsStr::to_str)
                .unwrap_or_default()
                .to_string();
            let (chora, how) = resolve(&label, &opts.registry, opts.deeds.as_deref());
            (path, label, chora, how)
        })
        .collect();
    let winners = identity_winners(
        resolved
            .iter()
            .map(|(_, label, chora, how)| (label.as_str(), chora, how)),
    );

    let mut planned = Vec::new();
    for (path, label, chora, how) in resolved {
        let detail = match &how {
            Resolution::Registry => String::new(),
            Resolution::RegistryFormerName { former, current } => {
                format!("former name {former} of {current}")
            }
            Resolution::Deed { path } => path.display().to_string(),
            Resolution::Unmapped { reason } => reason.clone(),
        };
        let chora_text = match &chora {
            ChoraRef::Mapped { uuid, .. } => uuid.as_str().to_string(),
            ChoraRef::Unmapped => "unmapped".to_string(),
        };
        let mut row = LoadedRow {
            label: label.clone(),
            octad_id: None,
            chora: chora_text.clone(),
            class: how.class(),
            detail,
            status: "failed",
            error: None,
        };

        // One octad per identity: a scan whose id another scan holds (the
        // same repository under an earlier or later name) is not loaded
        // over it.  The winner is named in the row.
        if let Some(winner) = winners.get(&chora_text) {
            if winner != &label {
                row.status = "skipped";
                row.octad_id = scan_octad_key(&label, &chora).map(|k| k.as_str().to_string());
                row.error = Some(format!(
                    "same chora id as `{winner}`, whose scan is loaded instead"
                ));
                planned.push(PlannedScan { row, write: None });
                continue;
            }
        }

        let write = (|| {
            let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
            let scan: Value = serde_json::from_str(&text).map_err(|e| format!("not JSON: {e}"))?;
            if !scan.is_object() {
                return Err("not a JSON object".to_string());
            }
            let source = format!("{}/{label}.json", opts.source_prefix);
            let write = scan_to_write(&label, &scan, chora, &source)?;
            let body = serde_json::to_string(&write).map_err(|e| e.to_string())?;
            Ok((write.id, body))
        })();
        match write {
            Ok(w) => planned.push(PlannedScan {
                row,
                write: Some(w),
            }),
            Err(e) => {
                row.error = Some(e);
                planned.push(PlannedScan { row, write: None });
            }
        }
    }
    Ok(planned)
}

/// Send planned scans to the server at `server`, in order.
///
/// A key the server already holds is updated in place (`PUT`), so loading
/// the same scans twice leaves one octad per repository.  A write the
/// server refuses is reported as failed and sending continues.
pub async fn send_planned(
    client: &reqwest::Client,
    server: &str,
    planned: Vec<PlannedScan>,
) -> LoadReport {
    let mut report = LoadReport::default();
    for PlannedScan { mut row, write } in planned {
        if let Some((key, body)) = write {
            match send(client, server, key.as_ref(), body).await {
                Ok((status, id)) => {
                    row.status = status;
                    row.octad_id = Some(id);
                }
                Err(e) => row.error = Some(e),
            }
        }
        report.rows.push(row);
    }
    report
}

/// For every chora id that more than one scan resolves to, the label whose
/// scan is loaded: the one whose name is the registry row's (the registry
/// is authoritative), then a registry former name, then a deed; ties go to
/// the first label in name order.  Ids held by one scan are not listed.
pub fn identity_winners<'a>(
    rows: impl IntoIterator<Item = (&'a str, &'a ChoraRef, &'a Resolution)>,
) -> BTreeMap<String, String> {
    let rank = |how: &Resolution| match how {
        Resolution::Registry => 0,
        Resolution::RegistryFormerName { .. } => 1,
        Resolution::Deed { .. } => 2,
        Resolution::Unmapped { .. } => 3,
    };
    let mut by_id: BTreeMap<String, Vec<(usize, &'a str)>> = BTreeMap::new();
    for (label, chora, how) in rows {
        if let ChoraRef::Mapped { uuid, .. } = chora {
            by_id
                .entry(uuid.as_str().to_string())
                .or_default()
                .push((rank(how), label));
        }
    }
    by_id
        .into_iter()
        .filter(|(_, claims)| claims.len() > 1)
        .filter_map(|(id, mut claims)| {
            claims.sort();
            claims.first().map(|(_, label)| (id, label.to_string()))
        })
        .collect()
}

/// POST the write; on 409 for a chosen key, PUT it instead.
async fn send(
    client: &reqwest::Client,
    server: &str,
    key: Option<&OctadKey>,
    body: String,
) -> Result<(&'static str, String), String> {
    let post = client
        .post(format!("{server}/octads"))
        .header("content-type", "application/json")
        .body(body.clone())
        .send()
        .await
        .map_err(|e| format!("POST: {e}"))?;
    let status = post.status().as_u16();
    let answer = post.text().await.map_err(|e| format!("POST body: {e}"))?;
    let id_of = |text: &str| {
        serde_json::from_str::<Value>(text)
            .ok()
            .and_then(|v| v.get("id").and_then(Value::as_str).map(str::to_string))
            .ok_or_else(|| format!("server answer has no id: {text}"))
    };
    match (status, key) {
        (201, _) => Ok(("created", id_of(&answer)?)),
        (409, Some(key)) => {
            let put = client
                .put(format!("{server}/octads/{}", key.as_str()))
                .header("content-type", "application/json")
                .body(body)
                .send()
                .await
                .map_err(|e| format!("PUT: {e}"))?;
            let status = put.status().as_u16();
            let answer = put.text().await.map_err(|e| format!("PUT body: {e}"))?;
            if status == 200 {
                Ok(("updated", id_of(&answer)?))
            } else {
                Err(format!("PUT answered {status}: {answer}"))
            }
        }
        _ => Err(format!("POST answered {status}: {answer}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::decode_write;

    const PANLL: &str = "7c88fa4f-896d-8d24-8389-196be4697013";

    fn registry() -> Registry {
        Registry::from_json(
            &format!(r#"[{{"name":"panll","uuid":"{PANLL}"}},{{"name":"bad","uuid":"nope"}}]"#),
            Some(
                r#"[{"name":"chora-registry","uuid":"a65b74d8-351a-89d9-a38d-aea470863b03",
                     "former":[{"github":"hyperpolymath/gv-clade-index"}]}]"#,
            ),
        )
        .unwrap()
    }

    #[test]
    fn the_registry_wins_and_its_archive_resolves_former_names() {
        let r = registry();
        let (chora, how) = resolve("panll", &r, None);
        assert_eq!(how, Resolution::Registry);
        assert!(matches!(
            chora,
            ChoraRef::Mapped {
                source: ChoraSource::ChoraRegistry,
                ..
            }
        ));

        let (chora, how) = resolve("gv-clade-index", &r, None);
        assert_eq!(how.class(), "registry-former-name");
        assert!(matches!(chora, ChoraRef::Mapped { .. }));

        let (chora, how) = resolve("bad", &r, None);
        assert_eq!(chora, ChoraRef::Unmapped);
        assert_eq!(how.class(), "unmapped");
    }

    #[test]
    fn a_deed_is_read_only_for_a_minted_uuid() {
        assert_eq!(
            deed_repo_uuid(&format!(
                "; :repo-uuid #uuid\"00000000-0000-8000-8000-000000000000\" (a comment)\n(deed\n  :repo-uuid #uuid\"{PANLL}\")"
            )),
            DeedId::Uuid(PANLL.to_string())
        );
        assert!(matches!(
            deed_repo_uuid(":repo-uuid #u8\"gv-clade-index:github.com/x/y\""),
            DeedId::NotAnId(r) if r.contains("#u8")
        ));
        assert!(matches!(
            deed_repo_uuid(":repo-uuid #u5\"github.com/x/y\""),
            DeedId::NotAnId(r) if r.contains("#u5")
        ));
        assert!(matches!(deed_repo_uuid("(deed)"), DeedId::NotAnId(_)));
        assert!(matches!(
            deed_repo_uuid(&format!(":repo-uuid #uuid\"{PANLL}\" :repo-uuid #uuid\"{PANLL}\"")),
            DeedId::NotAnId(r) if r.contains("more than once")
        ));
    }

    #[test]
    fn the_deed_fallback_applies_only_without_a_registry_row() {
        let dir = std::env::temp_dir().join(format!("verisim-scan-load-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("solo_chora.deed"),
            "(deed :repo-uuid #uuid\"0b6f8a52-3c1e-8d2a-9f60-1a2b3c4d5e6f\")",
        )
        .unwrap();
        std::fs::write(
            dir.join("panll_chora.deed"),
            "(deed :repo-uuid #uuid\"0b6f8a52-3c1e-8d2a-9f60-1a2b3c4d5e6f\")",
        )
        .unwrap();
        let r = registry();

        let (chora, how) = resolve("solo", &r, Some(&dir));
        assert_eq!(how.class(), "repo-deed");
        assert!(matches!(
            chora,
            ChoraRef::Mapped {
                source: ChoraSource::RepoDeed,
                ..
            }
        ));

        // The registry row wins over the repo's own deed.
        let (chora, _) = resolve("panll", &r, Some(&dir));
        assert!(matches!(&chora, ChoraRef::Mapped { uuid, .. } if uuid.as_str() == PANLL));

        let (chora, how) = resolve("nowhere", &r, Some(&dir));
        assert_eq!(chora, ChoraRef::Unmapped);
        assert!(matches!(how, Resolution::Unmapped { reason } if reason.contains("no repo deed")));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_scan_becomes_a_write_the_schema_accepts() {
        let scan: Value = serde_json::from_str(
            r#"{"language":"affinescript","schema_version":"2.6","weak_points":[
                {"category":"InsecureProtocol","severity":"Medium","location":"a.yml"},
                {"category":"PanicPath","severity":"Critical","file":"b.rs"}]}"#,
        )
        .unwrap();
        let (chora, _) = resolve("panll", &registry(), None);
        let write = scan_to_write("panll", &scan, chora, "scans/panll.json").unwrap();
        assert_eq!(
            write.id.as_ref().map(|k| k.as_str().to_string()),
            Some(format!("repo-health-{PANLL}"))
        );
        let text = serde_json::to_string(&write).unwrap();
        let judged = decode_write(&text).unwrap();
        let m = judged.metadata.unwrap();
        assert_eq!(m.entries()["scan.weak_points"], "2");
        assert_eq!(m.entries()["scan.critical"], "1");
        assert_eq!(m.entries()["scan.medium"], "1");
        assert_eq!(
            judged.body.as_deref(),
            Some("InsecureProtocol Medium a.yml\nPanicPath Critical b.rs")
        );
    }

    #[test]
    fn absent_weak_points_are_not_counted_as_zero() {
        let scan: Value = serde_json::from_str(r#"{"weak_points":null}"#).unwrap();
        let write = scan_to_write("x", &scan, ChoraRef::Unmapped, "s").unwrap();
        let m = write.metadata.unwrap();
        assert_eq!(m.entries()["scan.weak_points"], "absent in the scan file");
        assert!(!m.entries().contains_key("scan.critical"));
        assert_eq!(
            write.id.as_ref().map(|k| k.as_str()),
            Some("repo-health-unmapped-x")
        );
    }
    #[test]
    fn one_scan_per_identity_and_the_registry_name_wins() {
        let id = ChoraRef::Mapped {
            uuid: ChoraUuid::try_from(PANLL.to_string()).unwrap(),
            source: ChoraSource::ChoraRegistry,
        };
        let deed = Resolution::Deed {
            path: PathBuf::from("a_chora.deed"),
        };
        let former = Resolution::RegistryFormerName {
            former: "o/b".to_string(),
            current: "c".to_string(),
        };
        let unique = ChoraRef::Mapped {
            uuid: ChoraUuid::try_from("0b6f8a52-3c1e-8d2a-9f60-1a2b3c4d5e6f".to_string()).unwrap(),
            source: ChoraSource::RepoDeed,
        };
        let rows = [
            ("a", &id, &deed),
            ("b", &id, &former),
            ("c", &id, &Resolution::Registry),
            ("d", &unique, &Resolution::Registry),
            (
                "e",
                &ChoraRef::Unmapped,
                &Resolution::Unmapped {
                    reason: String::new(),
                },
            ),
            (
                "f",
                &ChoraRef::Unmapped,
                &Resolution::Unmapped {
                    reason: String::new(),
                },
            ),
        ];
        let winners = identity_winners(rows);
        assert_eq!(winners.len(), 1, "only a shared id is listed: {winners:?}");
        assert_eq!(winners[PANLL], "c");
        // Without the registry row, a former name beats a deed.
        let winners = identity_winners(rows.into_iter().take(2));
        assert_eq!(winners[PANLL], "b");
    }
    #[test]
    fn unmapped_keys_are_stable_and_never_shared() {
        let key = |l: &str| scan_octad_key(l, &ChoraRef::Unmapped).map(|k| k.as_str().to_string());
        assert_eq!(
            key("Apodeixis.jl").as_deref(),
            Some("repo-health-unmapped-Apodeixis_2ejl")
        );
        assert_eq!(key("a_b").as_deref(), Some("repo-health-unmapped-a_5fb"));
        assert_ne!(key("a.b"), key("a_2eb"));
        assert_eq!(key(&"x".repeat(200)), None);
    }
}
