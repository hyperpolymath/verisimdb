// SPDX-License-Identifier: MPL-2.0
// SPDX-FileCopyrightText: 2026 Jonathan D.A. Jewell (hyperpolymath) <j.d.a.jewell@open.ac.uk>
//
// Turn each octad fixture into an Idris2 module whose only claim is the
// verdict the manifest records.  The Idris type checker then judges the
// fixture by evaluating `decodeWrite` / `decodeRead` from
// src/abi/VeriSimDB/ABI/OctadSchema.idr.
//
// Standard library only, so CI builds it with plain `rustc` (no crates, no
// network).  The fixture text is read by the small JSON reader below rather
// than a library, for two reasons that matter to the correspondence:
//   * a library map collapses a repeated key (the last wins), so a fixture
//     that repeats a key would reach Idris without the repeat;
//   * `4326.0` must stay a fraction: serde refuses it for a u32, so integers
//     and fractions are kept apart (JInt / JFrac).
//
// Usage: gen_idris_fixtures <fixtures-dir> <out-dir>
// Writes <out-dir>/positive/*.idr (the recorded verdicts) and
// <out-dir>/negative/*.idr (each verdict flipped, which must be refused).

use std::fs;
use std::path::Path;
use std::process::exit;

enum J {
    Null,
    Bool(bool),
    Int(String),
    Frac(String),
    Str(String),
    Arr(Vec<J>),
    Obj(Vec<(String, J)>),
}

struct Reader<'a> {
    s: &'a [u8],
    i: usize,
    file: &'a str,
}

impl<'a> Reader<'a> {
    fn fail(&self, why: &str) -> ! {
        eprintln!("{}: offset {}: {}", self.file, self.i, why);
        exit(1);
    }
    fn ws(&mut self) {
        while self.i < self.s.len() && b" \t\n\r".contains(&self.s[self.i]) {
            self.i += 1;
        }
    }
    fn starts(&self, lit: &str) -> bool {
        self.s[self.i..].starts_with(lit.as_bytes())
    }
    fn value(&mut self) -> J {
        self.ws();
        match self.s.get(self.i) {
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"') => J::Str(self.string()),
            _ if self.starts("true") => {
                self.i += 4;
                J::Bool(true)
            }
            _ if self.starts("false") => {
                self.i += 5;
                J::Bool(false)
            }
            _ if self.starts("null") => {
                self.i += 4;
                J::Null
            }
            _ => self.number(),
        }
    }
    fn object(&mut self) -> J {
        self.i += 1;
        let mut members = Vec::new();
        self.ws();
        if self.s.get(self.i) == Some(&b'}') {
            self.i += 1;
            return J::Obj(members);
        }
        loop {
            self.ws();
            if self.s.get(self.i) != Some(&b'"') {
                self.fail("expected a member name");
            }
            let k = self.string();
            self.ws();
            if self.s.get(self.i) != Some(&b':') {
                self.fail("expected ':'");
            }
            self.i += 1;
            let v = self.value();
            members.push((k, v));
            self.ws();
            match self.s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    return J::Obj(members);
                }
                _ => self.fail("expected ',' or '}'"),
            }
        }
    }
    fn array(&mut self) -> J {
        self.i += 1;
        let mut items = Vec::new();
        self.ws();
        if self.s.get(self.i) == Some(&b']') {
            self.i += 1;
            return J::Arr(items);
        }
        loop {
            items.push(self.value());
            self.ws();
            match self.s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    return J::Arr(items);
                }
                _ => self.fail("expected ',' or ']'"),
            }
        }
    }
    fn string(&mut self) -> String {
        self.i += 1;
        let mut out = String::new();
        loop {
            let c = match self.s.get(self.i) {
                Some(&c) => c,
                None => self.fail("unterminated string"),
            };
            match c {
                b'"' => {
                    self.i += 1;
                    return out;
                }
                b'\\' => {
                    let e = self.s.get(self.i + 1).copied().unwrap_or(0);
                    let ch = match e {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'n' => '\n',
                        b't' => '\t',
                        _ => self.fail("escape outside the fixture subset (\\\" \\\\ \\/ \\n \\t)"),
                    };
                    out.push(ch);
                    self.i += 2;
                }
                c if c < 0x20 || c >= 0x7f => {
                    self.fail("fixtures are printable ASCII (plus \\n and \\t escapes)")
                }
                c => {
                    out.push(c as char);
                    self.i += 1;
                }
            }
        }
    }
    fn number(&mut self) -> J {
        let start = self.i;
        let digits = |r: &mut Self| {
            let s = r.i;
            while r.i < r.s.len() && r.s[r.i].is_ascii_digit() {
                r.i += 1;
            }
            r.i > s
        };
        if self.s.get(self.i) == Some(&b'-') {
            self.i += 1;
        }
        if !digits(self) {
            self.fail("expected a JSON value");
        }
        let mut frac = false;
        if self.s.get(self.i) == Some(&b'.') {
            self.i += 1;
            frac = true;
            if !digits(self) {
                self.fail("digits expected after '.'");
            }
        }
        if matches!(self.s.get(self.i), Some(b'e') | Some(b'E')) {
            self.i += 1;
            frac = true;
            if matches!(self.s.get(self.i), Some(b'+') | Some(b'-')) {
                self.i += 1;
            }
            if !digits(self) {
                self.fail("digits expected in exponent");
            }
        }
        // Only ASCII digits, signs, `.` and exponents were consumed above.
        let text = match std::str::from_utf8(&self.s[start..self.i]) {
            Ok(t) => t.to_string(),
            Err(_) => self.fail("number is not ASCII"),
        };
        if frac {
            J::Frac(text)
        } else {
            J::Int(text)
        }
    }
}

fn parse(text: &str, file: &str) -> J {
    let mut r = Reader {
        s: text.as_bytes(),
        i: 0,
        file,
    };
    let v = r.value();
    r.ws();
    if r.i != r.s.len() {
        r.fail("trailing text");
    }
    v
}

fn idris_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn idris_double(text: &str) -> String {
    let lower = text.to_lowercase();
    let (mant, exp) = match lower.split_once('e') {
        Some((m, e)) => (m.to_string(), Some(e.to_string())),
        None => (lower.clone(), None),
    };
    let mant = if mant.contains('.') {
        mant
    } else {
        format!("{mant}.0")
    };
    let lit = match exp {
        Some(e) => format!("{mant}e{e}"),
        None => mant,
    };
    if lit.starts_with('-') {
        format!("({lit})")
    } else {
        lit
    }
}

fn emit(v: &J) -> String {
    match v {
        J::Null => "JNull".into(),
        J::Bool(true) => "(JBool True)".into(),
        J::Bool(false) => "(JBool False)".into(),
        J::Int(t) if t.starts_with('-') => format!("(JInt ({t}))"),
        J::Int(t) => format!("(JInt {t})"),
        J::Frac(t) => format!("(JFrac {})", idris_double(t)),
        J::Str(s) => format!("(JString {})", idris_string(s)),
        J::Arr(xs) => format!(
            "(JArray [{}])",
            xs.iter().map(emit).collect::<Vec<_>>().join(", ")
        ),
        J::Obj(kvs) => format!(
            "(JObject [{}])",
            kvs.iter()
                .map(|(k, x)| format!("({}, {})", idris_string(k), emit(x)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn member<'a>(row: &'a J, key: &str) -> Option<&'a str> {
    match row {
        J::Obj(kvs) => kvs
            .iter()
            .find(|(k, _)| k == key)
            .and_then(|(_, v)| match v {
                J::Str(s) => Some(s.as_str()),
                _ => None,
            }),
        _ => None,
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        eprintln!("usage: gen_idris_fixtures <fixtures-dir> <out-dir>");
        exit(2);
    }
    let fixtures = Path::new(&args[1]);
    let out = Path::new(&args[2]);
    let manifest_path = fixtures.join("manifest.jsonl");
    let manifest = fs::read_to_string(&manifest_path).unwrap_or_else(|e| {
        eprintln!("{}: {e}", manifest_path.display());
        exit(2)
    });
    for sub in ["positive", "negative"] {
        let dir = out.join(sub);
        if let Err(e) = fs::create_dir_all(&dir) {
            eprintln!("{}: {e}", dir.display());
            exit(2);
        }
    }
    let mut count = 0;
    for line in manifest.lines().filter(|l| !l.trim().is_empty()) {
        let row = parse(line, "manifest.jsonl");
        let Some(file) = member(&row, "file") else {
            continue; // the comment line
        };
        let shape = member(&row, "shape").unwrap_or("");
        let verdict = member(&row, "verdict").unwrap_or("");
        let decoder = match shape {
            "write" => "decodeWrite",
            "read" => "decodeRead",
            _ => {
                eprintln!("{file}: bad shape `{shape}`");
                exit(1)
            }
        };
        let text = fs::read_to_string(fixtures.join(file)).unwrap_or_else(|e| {
            eprintln!("{file}: {e}");
            exit(1)
        });
        let json = emit(&parse(text.trim_end_matches('\n'), file));
        let name: String = format!(
            "Fx_{}",
            file.trim_end_matches(".json")
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect::<String>()
        );
        let (claim, flipped) = match verdict {
            "accept" => (
                format!("verdict : accepted ({decoder} fixture) = True\nverdict = Refl\n"),
                format!("verdict : accepted ({decoder} fixture) = False\nverdict = Refl\n"),
            ),
            "reject" => {
                let Some(err) = member(&row, "idris_error") else {
                    eprintln!("{file}: reject row without idris_error");
                    exit(1)
                };
                (
                    format!("verdict : {decoder} fixture = Left ({err})\nverdict = Refl\n"),
                    format!("verdict : accepted ({decoder} fixture) = True\nverdict = Refl\n"),
                )
            }
            _ => {
                eprintln!("{file}: bad verdict `{verdict}`");
                exit(1)
            }
        };
        let head = format!(
            "-- Generated by scripts/octad-schema/gen_idris_fixtures.rs. Do not edit.\nmodule {name}\n\nimport VeriSimDB.ABI.OctadSchema\n\n%default total\n%unbound_implicits off\n\nfixture : JValue\nfixture = {json}\n\n"
        );
        for (sub, body) in [("positive", &claim), ("negative", &flipped)] {
            let path = out.join(sub).join(format!("{name}.idr"));
            if let Err(e) = fs::write(&path, format!("{head}{body}")) {
                eprintln!("{}: {e}", path.display());
                exit(2);
            }
        }
        count += 1;
    }
    println!("generated {count} fixture module(s) and {count} flipped control(s)");
}
