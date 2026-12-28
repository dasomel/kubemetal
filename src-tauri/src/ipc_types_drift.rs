//! Drift guard between the Rust IPC types and their hand-written twins in
//! `src/types/ipc.ts`.
//!
//! The Rust side is rendered by specta (`#[cfg_attr(test, derive(specta::Type))]`, so the
//! release binary is untouched) through `specta_serde::PhasesFormat`, which applies the serde
//! attributes (`rename_all`, `tag`, `skip_serializing_if`, `default`, …) per direction: a
//! type whose serialize and deserialize shapes differ becomes `X_Serialize`/`X_Deserialize`.
//! Both TypeScript texts are then read by the same small parser and compared per type:
//!
//! - field names;
//! - presence, strictly: on the serialize side (IPC responses) "key may be missing"
//!   (`f?:`, only from `skip_serializing_if`) and "may be null" (`| null`, an `Option`
//!   serialized as `null`) must each match exactly — Rust `Option<T>` is `f: T | null`, not
//!   `f?: T`. On the deserialize side (command arguments) the TS twin may be stricter than
//!   what Rust accepts, never looser;
//! - string literal sets, but only where both sides are literal unions (real Rust enums);
//! - a coarse kind (number/string/boolean/array/object/named reference with its generic
//!   arguments), recursing into nested objects, arrays and serde-tagged unions.
//!
//! Known limits — deliberately not a full structural type checker:
//! - a Rust `String` against a TS literal union (`thermal_state`, `RagSearchResult.mode`) is
//!   accepted: the TS side is narrower, and nothing on the Rust side states the set;
//! - all Rust numeric types are `number` (no integer/float or precision distinction);
//! - TS-only types without a same-named Rust type are not compared.
//!
//! Stage 1 is types only — no `#[tauri::command]` or `invoke_handler` changes.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;

use specta::datatype::{DataType, Fields, NamedReferenceType, Primitive, Reference};

use crate::commands::{
    access, colima, data_ingest, deploy_target, guardrails, health, kagent, metrics, mlx, modelhub,
    port_forward, prefect, rag,
};
use crate::services::{
    cumetal, deploy_operation, health_classification, local_inference, mlx_lifecycle,
    mlx_serving_recovery, model_download, support_bundle, training_dataset,
};

const HAND_WRITTEN_TS: &str = include_str!("../../src/types/ipc.ts");

/// Every Rust type registered here must have a same-named export in `ipc.ts`. Nested types
/// are pulled in by specta and compared wherever a covered type references them, and any
/// nested type whose name also exists in `ipc.ts` is compared as a top-level pair too.
fn rust_types() -> specta::Types {
    specta::Types::default()
        .register::<access::CredentialItem>()
        .register::<access::ServiceAccess>()
        .register::<colima::AirgapAssetItem>()
        .register::<colima::AirgapLatestVersionReport>()
        .register::<colima::AirgapStatusReport>()
        .register::<colima::ClusterStatus>()
        .register::<data_ingest::IngestStatusResponse>()
        .register::<data_ingest::IngestedDatasetInfo>()
        .register::<deploy_target::PreflightReport>()
        .register::<guardrails::GuardrailEvent>()
        .register::<guardrails::GuardrailStatus>()
        .register::<health::DeployTargetHealth>()
        .register::<health::SystemHealthSummary>()
        .register::<health_classification::ComponentHealth>()
        .register::<health_classification::HealthComponents>()
        .register::<health_classification::HealthState>()
        .register::<kagent::KagentDiagnosticReport>()
        .register::<kagent::KagentModelConfigSummary>()
        .register::<kagent::KagentModelStatus>()
        .register::<kagent::KagentServingSummary>()
        .register::<metrics::BenchmarkHostEvidence>()
        .register::<metrics::GpuBenchmarkResult>()
        .register::<metrics::HardwareSpec>()
        .register::<metrics::SystemMetrics>()
        .register::<mlx::FineTuneConfig>()
        .register::<mlx::MlxEnvStatus>()
        .register::<mlx::MlxRuntime>()
        .register::<mlx::MlxStatus>()
        .register::<mlx::ServingStatus>()
        .register::<modelhub::DownloadStatus>()
        .register::<modelhub::HfModel>()
        .register::<modelhub::LocalModel>()
        .register::<port_forward::status::ForwardStatus>()
        .register::<modelhub::RegisteredModel>()
        .register::<prefect::EvalMetric>()
        .register::<prefect::FlowRunInfo>()
        .register::<prefect::PrefectStatus>()
        .register::<rag::DvcStatus>()
        .register::<rag::DvcVersionTag>()
        .register::<rag::RagQueryResponse>()
        .register::<rag::RagSearchResult>()
        .register::<rag::RetrievalProvenance>()
        .register::<rag::RetrieverHit>()
        .register::<cumetal::CumetalStatus>()
        .register::<cumetal::setup::CumetalSetupStatus>()
        .register::<deploy_operation::ConfirmedOperationTarget>()
        .register::<deploy_operation::DeployRiskClass>()
        .register::<deploy_operation::OperationSummary>()
        .register::<crate::services::deploy_target::BridgeState>()
        .register::<crate::services::deploy_target::DeployTarget>()
        .register::<mlx_lifecycle::marker::OrphanScan>()
        .register::<mlx_lifecycle::marker::OrphanedProcessInfo>()
        .register::<mlx_lifecycle::marker::UnreadableMarker>()
        .register::<mlx_lifecycle::serving_watchdog::ServingWatchdogStatus>()
        .register::<local_inference::LocalInferenceRuntimeKind>()
        .register::<local_inference::RuntimeLaunchConfig>()
        .register::<mlx_serving_recovery::MlxServingConfigSnapshot>()
        .register::<mlx_serving_recovery::ServingConfigHistoryEntry>()
        .register::<mlx_serving_recovery::ServingRuntimeFamily>()
        .register::<model_download::removal::RemovedStagingAttempt>()
        .register::<support_bundle::CapabilityMatrixInfo>()
        .register::<support_bundle::SupportBundleResult>()
        .register::<support_bundle::SupportBundleVerificationReport>()
        .register::<support_bundle::VerificationProblem>()
        .register::<training_dataset::TrainingDatasetInspection>()
}

/// Which serde direction(s) the TS twin describes. IPC responses are serialized by Rust;
/// command arguments are deserialized; a type that travels both ways must match both.
fn phases(ts_name: &str) -> &'static [&'static str] {
    match ts_name {
        // `run_mlx_finetune(config)`, `provision_mlops_stack`/`install_kagent(expected_target)`.
        "FineTuneConfig" | "ConfirmedOperationTarget" => &["Deserialize"],
        // `save_deploy_target(target) -> DeployTarget`; MlxRuntime is an argument and a field.
        "DeployTarget"
        | "BridgeState"
        | "MlxRuntime"
        | "LocalInferenceRuntimeKind"
        | "RuntimeLaunchConfig" => &["Serialize", "Deserialize"],
        _ => &["Serialize"],
    }
}

/// Documented, unavoidable differences: `("Type.field.path", reason)`. A path listed here
/// is not compared at all. Keep it short — every entry is a hole in the guard.
const ALLOWED_DIFFERENCES: &[(&str, &str)] = &[];

/// Rust's 64-bit/size integers and floats all cross IPC as a JSON number, and `ipc.ts`
/// writes them as `number`. specta refuses to render the 64-bit ones (precision) and
/// renders floats as `number | null` (serde_json writes NaN/inf as null); neither is a
/// field-shape difference this guard is about, so they are rendered as plain `number`.
fn numbers_as_number(dt: &mut DataType) {
    fn fields(f: &mut Fields) {
        match f {
            Fields::Unit => {}
            Fields::Unnamed(u) => u
                .fields
                .iter_mut()
                .filter_map(|f| f.ty.as_mut())
                .for_each(numbers_as_number),
            Fields::Named(n) => n
                .fields
                .iter_mut()
                .filter_map(|(_, f)| f.ty.as_mut())
                .for_each(numbers_as_number),
        }
    }
    match dt {
        DataType::Primitive(p) => {
            if matches!(
                p,
                Primitive::i64
                    | Primitive::u64
                    | Primitive::isize
                    | Primitive::usize
                    | Primitive::i128
                    | Primitive::u128
                    | Primitive::f16
                    | Primitive::f32
                    | Primitive::f64
                    | Primitive::f128
            ) {
                *p = Primitive::u32;
            }
        }
        DataType::List(l) => numbers_as_number(&mut l.ty),
        DataType::Map(m) => {
            numbers_as_number(m.key_ty_mut());
            numbers_as_number(m.value_ty_mut());
        }
        DataType::Struct(s) => fields(&mut s.fields),
        DataType::Enum(e) => e
            .variants
            .iter_mut()
            .for_each(|(_, v)| fields(&mut v.fields)),
        DataType::Tuple(t) => t.elements.iter_mut().for_each(numbers_as_number),
        DataType::Nullable(inner) => numbers_as_number(inner),
        DataType::Intersection(parts) => parts.iter_mut().for_each(numbers_as_number),
        DataType::Reference(Reference::Named(r)) => {
            if let NamedReferenceType::Inline { dt, .. } = &mut r.inner {
                numbers_as_number(dt)
            }
        }
        DataType::Reference(Reference::Opaque(_)) | DataType::Generic(_) => {}
    }
}

fn rust_side_typescript() -> String {
    let mut types = rust_types();
    types.for_each_named_mut(|ndt| {
        if let Some(ty) = ndt.ty.as_mut() {
            numbers_as_number(ty)
        }
    });
    specta_typescript::Typescript::default()
        .export(&types, specta_serde::PhasesFormat)
        .expect("specta should render every registered IPC type")
}

// ---------------------------------------------------------------------------------------
// A purpose-built parser for the subset of TypeScript used by type declaration files:
// `export interface X { f?: T; }` and `export type X = …;` with unions, string literals,
// inline object types, `T[]` and named/generic references.
// ---------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
enum Ty {
    /// `number`, `string`, `boolean`, `null`, `undefined`, `unknown`, …
    Prim(String),
    /// A string literal (enum variant).
    Lit(String),
    Obj(Vec<Member>),
    Arr(Box<Ty>),
    /// A named reference, with generic arguments (`Record<K, V>`).
    Ref(String, Vec<Ty>),
    Union(Vec<Ty>),
}

#[derive(Clone, Debug, PartialEq)]
struct Member {
    name: String,
    optional: bool,
    ty: Ty,
}

impl fmt::Display for Ty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Ty::Prim(p) => write!(f, "{p}"),
            Ty::Lit(l) => write!(f, "'{l}'"),
            Ty::Obj(members) => {
                write!(f, "{{ ")?;
                for m in members {
                    write!(
                        f,
                        "{}{}: {}; ",
                        m.name,
                        if m.optional { "?" } else { "" },
                        m.ty
                    )?;
                }
                write!(f, "}}")
            }
            Ty::Arr(inner) => match **inner {
                Ty::Union(_) => write!(f, "({inner})[]"),
                _ => write!(f, "{inner}[]"),
            },
            Ty::Ref(name, args) if args.is_empty() => write!(f, "{name}"),
            Ty::Ref(name, args) => {
                let args: Vec<String> = args.iter().map(ToString::to_string).collect();
                write!(f, "{name}<{}>", args.join(", "))
            }
            Ty::Union(alts) => {
                let alts: Vec<String> = alts.iter().map(ToString::to_string).collect();
                write!(f, "{}", alts.join(" | "))
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Ident(String),
    Str(String),
    Num(String),
    Punct(char),
}

fn tokenize(src: &str) -> Vec<Tok> {
    let chars: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if c == '/' && chars.get(i + 1) == Some(&'/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i += 2;
        } else if c == '\'' || c == '"' {
            let mut s = String::new();
            i += 1;
            while i < chars.len() && chars[i] != c {
                s.push(chars[i]);
                i += 1;
            }
            i += 1;
            out.push(Tok::Str(s));
        } else if c.is_ascii_digit()
            || (c == '-' && chars.get(i + 1).is_some_and(char::is_ascii_digit))
        {
            let mut s = String::from(c);
            i += 1;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '.') {
                s.push(chars[i]);
                i += 1;
            }
            out.push(Tok::Num(s));
        } else if c.is_alphabetic() || c == '_' || c == '$' {
            let mut s = String::new();
            while i < chars.len()
                && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '$')
            {
                s.push(chars[i]);
                i += 1;
            }
            out.push(Tok::Ident(s));
        } else {
            out.push(Tok::Punct(c));
            i += 1;
        }
    }
    out
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    fn is_punct(&self, c: char) -> bool {
        self.peek() == Some(&Tok::Punct(c))
    }

    fn eat_punct(&mut self, c: char) -> bool {
        let hit = self.is_punct(c);
        if hit {
            self.pos += 1;
        }
        hit
    }

    fn expect_punct(&mut self, c: char) -> Result<(), String> {
        if self.eat_punct(c) {
            Ok(())
        } else {
            Err(format!(
                "expected `{c}`, found {:?} at token {}",
                self.peek(),
                self.pos
            ))
        }
    }

    fn ident(&mut self) -> Result<String, String> {
        match self.toks.get(self.pos).cloned() {
            Some(Tok::Ident(s)) | Some(Tok::Str(s)) => {
                self.pos += 1;
                Ok(s)
            }
            other => Err(format!(
                "expected identifier, found {other:?} at token {}",
                self.pos
            )),
        }
    }

    fn ty(&mut self) -> Result<Ty, String> {
        self.eat_punct('|');
        let mut alts = vec![self.postfix()?];
        while self.eat_punct('|') {
            alts.push(self.postfix()?);
        }
        Ok(if alts.len() == 1 {
            alts.pop().unwrap()
        } else {
            Ty::Union(alts)
        })
    }

    fn postfix(&mut self) -> Result<Ty, String> {
        let mut t = self.primary()?;
        while self.is_punct('[') && self.toks.get(self.pos + 1) == Some(&Tok::Punct(']')) {
            self.pos += 2;
            t = Ty::Arr(Box::new(t));
        }
        Ok(t)
    }

    fn primary(&mut self) -> Result<Ty, String> {
        match self.toks.get(self.pos).cloned() {
            Some(Tok::Punct('{')) => {
                self.pos += 1;
                let members = self.members('}')?;
                Ok(Ty::Obj(members))
            }
            Some(Tok::Punct('(')) => {
                self.pos += 1;
                let t = self.ty()?;
                self.expect_punct(')')?;
                Ok(t)
            }
            Some(Tok::Str(s)) => {
                self.pos += 1;
                Ok(Ty::Lit(s))
            }
            Some(Tok::Num(n)) => {
                self.pos += 1;
                Ok(Ty::Prim(format!("number literal {n}")))
            }
            Some(Tok::Ident(name)) => {
                self.pos += 1;
                if matches!(
                    name.as_str(),
                    "number"
                        | "string"
                        | "boolean"
                        | "null"
                        | "undefined"
                        | "unknown"
                        | "any"
                        | "never"
                ) {
                    return Ok(Ty::Prim(name));
                }
                let mut args = Vec::new();
                if self.eat_punct('<') {
                    loop {
                        args.push(self.ty()?);
                        if !self.eat_punct(',') {
                            break;
                        }
                    }
                    self.expect_punct('>')?;
                }
                if name == "Array" && args.len() == 1 {
                    return Ok(Ty::Arr(Box::new(args.pop().unwrap())));
                }
                Ok(Ty::Ref(name, args))
            }
            other => Err(format!("unexpected token {other:?} at {}", self.pos)),
        }
    }

    fn members(&mut self, close: char) -> Result<Vec<Member>, String> {
        let mut members = Vec::new();
        while !self.eat_punct(close) {
            let name = self.ident()?;
            let optional = self.eat_punct('?');
            self.expect_punct(':')?;
            let ty = self.ty()?;
            members.push(Member { name, optional, ty });
            if !self.eat_punct(';') {
                self.eat_punct(',');
            }
        }
        Ok(members)
    }
}

/// `export interface X {…}` / `export type X = …;` declarations of a TypeScript text.
fn parse_declarations(src: &str) -> Result<BTreeMap<String, Ty>, String> {
    let mut p = Parser {
        toks: tokenize(src),
        pos: 0,
    };
    let mut out = BTreeMap::new();
    while p.pos < p.toks.len() {
        if p.peek() != Some(&Tok::Ident("export".into())) {
            p.pos += 1;
            continue;
        }
        p.pos += 1;
        let kind = p.ident()?;
        let name = p.ident()?;
        let ty = match kind.as_str() {
            "interface" => {
                p.expect_punct('{')?;
                Ty::Obj(p.members('}')?)
            }
            "type" => {
                p.expect_punct('=')?;
                p.ty()?
            }
            other => return Err(format!("unsupported `export {other} {name}`")),
        };
        p.eat_punct(';');
        if out.insert(name.clone(), ty).is_some() {
            return Err(format!("`{name}` is declared twice"));
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------
// Comparison
// ---------------------------------------------------------------------------------------

struct Side<'a> {
    decls: &'a BTreeMap<String, Ty>,
}

impl Side<'_> {
    /// Flattens unions and resolves references to declarations of this side, returning the
    /// alternatives and the declaration name when `ty` was a single named reference.
    fn alternatives(&self, ty: &Ty) -> Vec<Ty> {
        let mut out = Vec::new();
        self.flatten(ty, &mut out, 0);
        out
    }

    fn flatten(&self, ty: &Ty, out: &mut Vec<Ty>, depth: usize) {
        match ty {
            Ty::Union(alts) => alts.iter().for_each(|a| self.flatten(a, out, depth)),
            Ty::Ref(name, args) if args.is_empty() && depth < 16 => match self.decls.get(name) {
                Some(def) => self.flatten(def, out, depth + 1),
                None => out.push(ty.clone()),
            },
            other => out.push(other.clone()),
        }
    }
}

fn is_nullish(t: &Ty) -> bool {
    matches!(t, Ty::Prim(p) if p == "null" || p == "undefined")
}

/// `X` for `X` or `X | null`: the one argument-less named reference, ignoring null.
fn single_named_ref(ty: &Ty) -> Option<String> {
    let alts: Vec<&Ty> = match ty {
        Ty::Union(alts) => alts.iter().filter(|a| !is_nullish(a)).collect(),
        other => vec![other],
    };
    match alts.as_slice() {
        [Ty::Ref(name, args)] if args.is_empty() => Some(name.clone()),
        _ => None,
    }
}

fn kind(t: &Ty) -> String {
    match t {
        Ty::Lit(_) => "string".into(),
        Ty::Prim(p) if p.starts_with("number") => "number".into(),
        Ty::Prim(p) => p.clone(),
        Ty::Obj(_) => "object".into(),
        Ty::Arr(_) => "array".into(),
        Ty::Ref(name, _) => format!("ref {name}"),
        Ty::Union(_) => "union".into(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Direction {
    /// Rust serializes (responses): presence must match exactly.
    Serialize,
    /// Rust deserializes (arguments): TS may promise more presence than Rust requires.
    Deserialize,
}

struct Checker<'a> {
    rust: Side<'a>,
    ts: Side<'a>,
    allowed: HashSet<&'static str>,
    direction: Direction,
    visited: HashSet<(String, String, Direction)>,
    errors: Vec<String>,
}

impl Checker<'_> {
    fn fail(&mut self, path: &str, msg: String) {
        self.errors.push(format!("{path}: {msg}"));
    }

    /// Compares two types whose null/undefined alternatives have already been judged by
    /// the caller (field absent-ability) — remaining nullish alternatives are ignored.
    fn compare(&mut self, path: &str, rust: &Ty, ts: &Ty) {
        if self.allowed.contains(path) {
            return;
        }
        // A named pair is compared once per direction, wherever it is referenced from
        // (`GuardrailStatus` directly and as `SystemHealthSummary.guardrails: … | null`).
        if let (Some(r), Some(t)) = (single_named_ref(rust), single_named_ref(ts)) {
            if !self.visited.insert((r, t, self.direction)) {
                return;
            }
        }
        let r_alts: Vec<Ty> = self
            .rust
            .alternatives(rust)
            .into_iter()
            .filter(|t| !is_nullish(t))
            .collect();
        let t_alts: Vec<Ty> = self
            .ts
            .alternatives(ts)
            .into_iter()
            .filter(|t| !is_nullish(t))
            .collect();
        let both = || format!("Rust `{rust}` vs TS `{ts}`");

        // Enum variants: compare literal sets when both sides are pure literal unions.
        let lits = |alts: &[Ty]| -> Option<BTreeSet<String>> {
            alts.iter()
                .map(|a| match a {
                    Ty::Lit(l) => Some(l.clone()),
                    _ => None,
                })
                .collect()
        };
        if let (Some(rl), Some(tl)) = (lits(&r_alts), lits(&t_alts)) {
            if rl != tl {
                let only_r: Vec<_> = rl.difference(&tl).collect();
                let only_t: Vec<_> = tl.difference(&rl).collect();
                self.fail(
                    path,
                    format!(
                        "variants differ — only in Rust {only_r:?}, only in TS {only_t:?} ({})",
                        both()
                    ),
                );
            }
            return;
        }

        let r_kinds: BTreeSet<String> = r_alts.iter().map(kind).collect();
        let t_kinds: BTreeSet<String> = t_alts.iter().map(kind).collect();
        if r_kinds != t_kinds {
            self.fail(
                path,
                format!("kind differs {r_kinds:?} vs {t_kinds:?} ({})", both()),
            );
            return;
        }

        let objs = |alts: &[Ty]| -> Vec<Vec<Member>> {
            alts.iter()
                .filter_map(|a| match a {
                    Ty::Obj(m) => Some(m.clone()),
                    _ => None,
                })
                .collect()
        };
        let (r_objs, t_objs) = (objs(&r_alts), objs(&t_alts));
        match (r_objs.len(), t_objs.len()) {
            (0, 0) => {}
            (1, 1) => self.compare_members(path, &r_objs[0], &t_objs[0]),
            _ => self.compare_tagged(path, &r_objs, &t_objs, &both()),
        }

        let arrs = |alts: &[Ty]| -> Vec<Ty> {
            alts.iter()
                .filter_map(|a| match a {
                    Ty::Arr(inner) => Some((**inner).clone()),
                    _ => None,
                })
                .collect()
        };
        let (r_arrs, t_arrs) = (arrs(&r_alts), arrs(&t_alts));
        if r_arrs.len() > 1 || t_arrs.len() > 1 {
            self.fail(
                path,
                format!(
                    "more than one array alternative cannot be compared ({})",
                    both()
                ),
            );
        }
        // Unresolved references with generic arguments (`Record<K, V>`): compare the arguments.
        let generic = |alts: &[Ty]| -> BTreeMap<String, Vec<Ty>> {
            alts.iter()
                .filter_map(|a| match a {
                    Ty::Ref(name, args) if !args.is_empty() => Some((name.clone(), args.clone())),
                    _ => None,
                })
                .collect()
        };
        let (r_gen, t_gen) = (generic(&r_alts), generic(&t_alts));
        for (name, r_args) in &r_gen {
            match t_gen.get(name) {
                Some(t_args) if t_args.len() == r_args.len() => {
                    for (i, (ra, ta)) in r_args.iter().zip(t_args).enumerate() {
                        self.compare(&format!("{path}<{name}#{i}>"), ra, ta);
                    }
                }
                _ => self.fail(
                    path,
                    format!("generic arguments of `{name}` differ ({})", both()),
                ),
            }
        }
        if t_gen.keys().any(|k| !r_gen.contains_key(k)) {
            self.fail(path, format!("generic references differ ({})", both()));
        }
        if let ([r], [t]) = (r_arrs.as_slice(), t_arrs.as_slice()) {
            let (r_null, t_null) = (self.has_null(&self.rust, r), self.has_null(&self.ts, t));
            if r_null != t_null {
                self.fail(
                    &format!("{path}[]"),
                    format!("element nullability differs (Rust `{r}` vs TS `{t}`)"),
                );
            }
            self.compare(&format!("{path}[]"), r, t);
        }
    }

    fn has_null(&self, side: &Side<'_>, t: &Ty) -> bool {
        side.alternatives(t).iter().any(is_nullish)
    }

    fn compare_members(&mut self, path: &str, rust: &[Member], ts: &[Member]) {
        let r_names: BTreeSet<&str> = rust.iter().map(|m| m.name.as_str()).collect();
        let t_names: BTreeSet<&str> = ts.iter().map(|m| m.name.as_str()).collect();
        for name in r_names.difference(&t_names) {
            let p = format!("{path}.{name}");
            if !self.allowed.contains(p.as_str()) {
                let m = rust.iter().find(|m| m.name == *name).unwrap();
                self.fail(
                    &p,
                    format!(
                        "field only in Rust (`{}: {}`), missing in ipc.ts",
                        m.name, m.ty
                    ),
                );
            }
        }
        for name in t_names.difference(&r_names) {
            let p = format!("{path}.{name}");
            if !self.allowed.contains(p.as_str()) {
                let m = ts.iter().find(|m| m.name == *name).unwrap();
                self.fail(
                    &p,
                    format!(
                        "field only in ipc.ts (`{}: {}`), missing in Rust",
                        m.name, m.ty
                    ),
                );
            }
        }
        for r in rust {
            let Some(t) = ts.iter().find(|t| t.name == r.name) else {
                continue;
            };
            let p = format!("{path}.{}", r.name);
            if self.allowed.contains(p.as_str()) {
                continue;
            }
            let r_null = self.has_null(&self.rust, &r.ty);
            let t_null = self.has_null(&self.ts, &t.ty);
            let ok = match self.direction {
                Direction::Serialize => r.optional == t.optional && r_null == t_null,
                Direction::Deserialize => (!t.optional || r.optional) && (!t_null || r_null),
            };
            if !ok {
                let show = |m: &Member, null: bool| {
                    format!(
                        "`{}{}: {}` (key {}, {})",
                        m.name,
                        if m.optional { "?" } else { "" },
                        m.ty,
                        if m.optional {
                            "may be missing"
                        } else {
                            "always present"
                        },
                        if null { "may be null" } else { "never null" }
                    )
                };
                self.fail(
                    &p,
                    format!(
                        "optionality differs ({:?}) — Rust {} vs TS {}",
                        self.direction,
                        show(r, r_null),
                        show(t, t_null)
                    ),
                );
            }
            self.compare(&p, &r.ty, &t.ty);
        }
    }

    /// Unions of objects (serde tagged enums): pair variants by a shared literal tag field.
    fn compare_tagged(&mut self, path: &str, rust: &[Vec<Member>], ts: &[Vec<Member>], both: &str) {
        let tag_of = |side: &Side<'_>, obj: &[Member], field: &str| -> Option<String> {
            let m = obj.iter().find(|m| m.name == field)?;
            match side.alternatives(&m.ty).as_slice() {
                [Ty::Lit(l)] => Some(l.clone()),
                _ => None,
            }
        };
        let candidates: Vec<String> = rust
            .first()
            .map(|o| o.iter().map(|m| m.name.clone()).collect())
            .unwrap_or_default();
        let tag = candidates.into_iter().find(|f| {
            rust.iter().all(|o| tag_of(&self.rust, o, f).is_some())
                && ts.iter().all(|o| tag_of(&self.ts, o, f).is_some())
        });
        let Some(tag) = tag else {
            self.fail(
                path,
                format!(
                    "object unions without a shared literal tag field cannot be compared ({both})"
                ),
            );
            return;
        };
        let index = |side: &Side<'_>, objs: &[Vec<Member>]| -> BTreeMap<String, Vec<Member>> {
            objs.iter()
                .map(|o| (tag_of(side, o, &tag).unwrap(), o.clone()))
                .collect()
        };
        let (ri, ti) = (index(&self.rust, rust), index(&self.ts, ts));
        let (rk, tk): (BTreeSet<_>, BTreeSet<_>) =
            (ri.keys().cloned().collect(), ti.keys().cloned().collect());
        if rk != tk {
            self.fail(
                path,
                format!(
                    "`{tag}` variants differ — only in Rust {:?}, only in TS {:?} ({both})",
                    rk.difference(&tk).collect::<Vec<_>>(),
                    tk.difference(&rk).collect::<Vec<_>>()
                ),
            );
        }
        for (key, r) in &ri {
            if let Some(t) = ti.get(key) {
                self.compare_members(&format!("{path}<{tag}={key}>"), r, t);
            }
        }
    }
}

fn drift_report(rust_ts: &str, hand_ts: &str) -> (Vec<String>, Vec<String>) {
    let rust = parse_declarations(rust_ts).expect("parse specta output");
    let ts = parse_declarations(hand_ts).expect("parse src/types/ipc.ts");
    let mut checker = Checker {
        rust: Side { decls: &rust },
        ts: Side { decls: &ts },
        allowed: ALLOWED_DIFFERENCES.iter().map(|(p, _)| *p).collect(),
        direction: Direction::Serialize,
        visited: HashSet::new(),
        errors: Vec::new(),
    };
    // `PhasesFormat` splits a type into `X_Serialize`/`X_Deserialize` only where serde
    // behaves differently by direction (e.g. `#[serde(default)]` makes a field optional
    // only when deserializing).
    let base = |name: &str| {
        name.strip_suffix("_Serialize")
            .or_else(|| name.strip_suffix("_Deserialize"))
            .unwrap_or(name)
            .to_string()
    };
    let shared: BTreeSet<String> = rust
        .keys()
        .map(|k| base(k))
        .filter(|k| ts.contains_key(k))
        .collect();
    for name in &shared {
        for phase in phases(name) {
            let phased = format!("{name}_{phase}");
            let (rust_name, path) = if rust.contains_key(&phased) {
                (phased, format!("{name}({phase})"))
            } else {
                (name.clone(), name.clone())
            };
            checker.direction = if *phase == "Deserialize" {
                Direction::Deserialize
            } else {
                Direction::Serialize
            };
            checker.compare(
                &path,
                &Ty::Ref(rust_name, vec![]),
                &Ty::Ref(name.clone(), vec![]),
            );
        }
    }
    (shared.into_iter().collect(), checker.errors)
}

#[test]
fn registered_rust_ipc_types_all_have_a_same_named_ts_twin() {
    let ts = parse_declarations(HAND_WRITTEN_TS).expect("parse src/types/ipc.ts");
    let types = rust_types();
    let missing: Vec<String> = types
        .roots()
        .filter_map(|root| match root {
            DataType::Reference(Reference::Named(r)) => {
                types.get(r).map(|ndt| ndt.name.to_string())
            }
            _ => None,
        })
        .filter(|name| !ts.contains_key(name))
        .collect();
    assert_eq!(
        types.roots().len(),
        65,
        "root count changed — update the expectation with the list"
    );
    assert!(
        missing.is_empty(),
        "registered Rust IPC types without a same-named export in src/types/ipc.ts: {missing:?}"
    );
}

#[test]
fn ipc_ts_matches_rust_ipc_types() {
    let (shared, errors) = drift_report(&rust_side_typescript(), HAND_WRITTEN_TS);
    assert!(
        shared.len() >= 64,
        "only {} shared types compared: {shared:?}",
        shared.len()
    );
    assert!(
        errors.is_empty(),
        "src/types/ipc.ts drifted from the Rust IPC types ({} difference(s)):\n  {}",
        errors.len(),
        errors.join("\n  ")
    );
}

#[test]
fn drift_check_catches_renamed_missing_and_optionality_changes() {
    let rust = "export type A = { x: number, y: string | null, z?: number, k: 'a' | 'b', o: B, \
                r: Record<string, number> };\n\
                export type B = { kind: 'p' } | { kind: 'q'; v: number[] };";
    let same = "export interface A { x: number; y: string | null; z?: number; k: 'a' | 'b'; o: B; \
                r: Record<string, number> }\n\
                export type B = { kind: 'p' } | { kind: 'q'; v: number[] };";
    assert_eq!(drift_report(rust, same).1, Vec::<String>::new());

    let drifted = "export interface A { x_renamed: number; y?: string; z: number | null; \
                   k: 'a' | 'c'; o: B; r: Record<string, string> }\n\
                   export type B = { kind: 'p' } | { kind: 'q'; v: string[] };";
    let errors = drift_report(rust, drifted).1.join("\n");
    for needle in [
        "A.x: field only in Rust",
        "A.x_renamed: field only in ipc.ts",
        // Rust `Option<T>` is sent as `null`; `f?: T` hides that.
        "A.y: optionality differs",
        "A.z: optionality differs",
        "A.k: variants differ",
        "A.o<kind=q>.v[]: kind differs",
        "A.r<Record#1>: kind differs",
    ] {
        assert!(errors.contains(needle), "expected `{needle}` in:\n{errors}");
    }

    let two_arrays = "export interface A { x: number; y: string | null; z?: number; \
                      k: 'a' | 'b'; o: B; r: Record<string, number> | number[] | string[] }\n\
                      export type B = { kind: 'p' } | { kind: 'q'; v: number[] };";
    let errors = drift_report(rust, two_arrays).1.join("\n");
    assert!(errors.contains("A.r: kind differs"), "{errors}");
}

#[test]
fn request_types_may_be_stricter_in_ts_but_not_looser() {
    let rust = "export type FineTuneConfig_Deserialize = { a: string, b?: number | null };";
    let stricter = "export interface FineTuneConfig { a: string; b: number }";
    assert_eq!(drift_report(rust, stricter).1, Vec::<String>::new());
    let looser = "export interface FineTuneConfig { a?: string; b?: number | null }";
    let errors = drift_report(rust, looser).1.join("\n");
    assert!(
        errors.contains("FineTuneConfig(Deserialize).a: optionality differs"),
        "{errors}"
    );
}
