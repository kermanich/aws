//! What is wanted against what is there. A value that AWS writes in another way is not a
//! difference, and what nobody wrote is not one either.
use kermanich_model::{
    Compare, Definition, Field, Type, Value,
    cloud::{document, is_settings, same, settings, tidy},
    value::Map,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const MARK: &str = "kermanich:";

#[derive(Clone, Debug, PartialEq)]
pub struct Diff {
    /// Without `spec.`.
    pub path: String,
    pub wanted: Value,
    pub found: Value,
    /// `None`: AWS rewrites this value, and nobody can tell whether it means the same.
    pub certain: bool,
}
impl Diff {
    pub fn top(&self) -> &str {
        self.path.split('.').next().unwrap_or_default()
    }
}

/// What was true when everything last matched. Digests only, and short values of fields that
/// nobody wrote, so that the report can name them.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Memory {
    /// Digest of each property as it was last applied.
    pub applied: BTreeMap<String, String>,
    /// Path, with the digests of a wanted value and of what AWS made of it.
    pub pairs: BTreeMap<String, (String, String)>,
    /// Properties that nobody wrote, as AWS had them.
    pub open: BTreeMap<String, Value>,
    /// The object that a new one has replaced and that still has to go.
    pub old: Option<String>,
    /// The property that protects the old one against being deleted, if it was switched on.
    pub guard: Option<String>,
    /// What the new object is made with. It counts as applied only when that object exists: the
    /// create can be turned away, and then nothing has changed.
    pub new: Option<BTreeMap<String, String>>,
    /// A change that was sent, by its step, and when it was first seen as done.
    pub since: Option<(String, u64)>,
    /// The newest version of a launch template before the change that was sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<Value>,
}
impl Memory {
    pub fn of(v: &Value) -> Memory {
        v.parse().unwrap_or_default()
    }
    pub fn value(&self) -> Value {
        Value::from_typed(self).unwrap_or(Value::Null)
    }
}

/// Digest that does not change with the way a value is written.
pub fn digest(rule: Compare, v: &Value) -> String {
    let plain = match rule {
        Compare::Document => tidy(&document(v)),
        Compare::Set => match tidy(v) {
            Value::List(mut l) => {
                l.sort();
                Value::List(l)
            }
            v => v,
        },
        _ => tidy(v),
    };
    plain.digest().chars().take(16).collect()
}

/// Our own marks, and tags that AWS sets itself.
fn foreign(key: &str) -> bool {
    !key.starts_with(MARK) && !key.starts_with("aws:")
}
/// Tags as a map, whichever form a type uses.
pub fn tags(v: &Value) -> BTreeMap<String, Value> {
    match v {
        Value::Map(m) => m.clone().into_iter().collect(),
        Value::List(l) => l
            .iter()
            .filter_map(|t| {
                Some((t.get("Key")?.as_text()?.to_owned(), t.get("Value").cloned().unwrap_or_default()))
            })
            .collect(),
        _ => BTreeMap::new(),
    }
}

/// All differences. `real` is what AWS says; properties that are not in it and cannot be read back
/// are left out.
pub fn diffs(d: &Definition, wanted: &Value, real: &Value, m: &Memory) -> Vec<Diff> {
    let mut out = Vec::new();
    let (Type::Object(fields), Some(w)) = (d.spec.shape(), wanted.as_map()) else { return out };
    let tag = d.cloud.as_ref().map(|c| c.tags.property.as_str()).unwrap_or_default();
    for (k, v) in w {
        let (Some(f), r) = (fields.get(k), real.get(k).unwrap_or(&Value::Null)) else { continue };
        if k == tag {
            let (a, b) = (tags(v), tags(r));
            for key in a.keys().chain(b.keys().filter(|k| !a.contains_key(*k))).filter(|k| foreign(k)) {
                let x = |m: &BTreeMap<String, Value>| m.get(key).cloned().unwrap_or(Value::Null);
                if !matches!(same(Compare::Exact, &x(&a), &x(&b)), Some(true)) {
                    out.push(Diff { path: format!("{k}.{key}"), wanted: x(&a), found: x(&b), certain: true });
                }
            }
            continue;
        }
        // Only the settings that somebody wrote. All others are what AWS usually takes.
        if is_settings(k, f) && v.is_known() {
            walk(f, v, &settings(v, r), k, m, &mut out);
        } else {
            walk(f, v, r, k, m, &mut out);
        }
    }
    out
}
fn walk(f: &Field, w: &Value, r: &Value, at: &str, m: &Memory, out: &mut Vec<Diff>) {
    if !f.readable || !w.is_known() {
        return;
    }
    // Empty and absent are the same to AWS.
    let nothing = |v: &Value| match v {
        Value::Null => true,
        Value::List(l) => l.is_empty(),
        Value::Map(m) => m.is_empty(),
        Value::Text(t) => t.is_empty(),
        _ => false,
    };
    if nothing(w) && nothing(r) {
        return;
    }
    // AWS made this of the same wanted value before. Anything else now is a real difference.
    let known = m.pairs.get(at).filter(|p| p.0 == digest(f.compare, w));
    if known.is_some_and(|p| p.1 == digest(f.compare, r)) {
        return;
    }
    let mut differs =
        |certain| out.push(Diff { path: at.into(), wanted: w.clone(), found: r.clone(), certain });
    match (f.shape(), w, r) {
        _ if f.compare == Compare::Document => {
            if same(Compare::Document, w, r) != Some(true) {
                differs(true);
            }
        }
        (Type::Object(fields), Value::Map(a), Value::Map(b)) => {
            for (k, v) in a {
                if let Some(x) = fields.get(k) {
                    walk(x, v, b.get(k).unwrap_or(&Value::Null), &format!("{at}.{k}"), m, out);
                }
            }
        }
        (Type::Map(x), Value::Map(a), Value::Map(b)) => {
            for k in a.keys().chain(b.keys().filter(|k| !a.contains_key(*k))) {
                let of = |m: &Map| m.get(k).cloned().unwrap_or(Value::Null);
                walk(x, &of(a), &of(b), &format!("{at}.{k}"), m, out);
            }
        }
        (Type::List(x), Value::List(a), Value::List(b)) if f.compare == Compare::Set => {
            set(x, a, b, at, m, out)
        }
        (Type::List(x), Value::List(a), Value::List(b)) if a.len() == b.len() => {
            for (i, (p, q)) in a.iter().zip(b).enumerate() {
                walk(x, p, q, &format!("{at}.{i}"), m, out);
            }
        }
        _ => match same(f.compare, w, r) {
            Some(true) => {}
            Some(false) => differs(true),
            None => differs(known.is_some()),
        },
    }
}
/// Elements without an order: each wanted one needs a real one of its own.
fn set(x: &Field, a: &[Value], b: &[Value], at: &str, m: &Memory, out: &mut Vec<Diff>) {
    let mut free: Vec<usize> = (0..b.len()).collect();
    let mut missing = Vec::new();
    for (i, w) in a.iter().enumerate() {
        let covers = |j: &usize| {
            let mut d = Vec::new();
            walk(x, w, &b[*j], &format!("{at}.{i}"), m, &mut d);
            d.is_empty()
        };
        // The one with the fewest additions first, so that a plain rule does not take the place of
        // one that says more.
        let best = free.iter().copied().filter(covers).min_by_key(|j| b[*j].as_map().map_or(0, |m| m.len()));
        match best {
            Some(j) => free.retain(|f| *f != j),
            None => missing.push(i),
        }
    }
    // Next, elements that differ only in values which AWS rewrites.
    missing.retain(|i| {
        let only_rewritten = |j: &usize| {
            let mut d = Vec::new();
            walk(x, &a[*i], &b[*j], &format!("{at}.{i}"), m, &mut d);
            d.iter().all(|d| !d.certain).then_some((d.len(), *j, d))
        };
        let Some((_, j, d)) = free.iter().filter_map(only_rewritten).min_by_key(|x| (x.0, x.1)) else {
            return true;
        };
        free.retain(|f| *f != j);
        out.extend(d);
        false
    });
    if let ([i], [j]) = (&missing[..], &free[..]) {
        let before = out.len();
        walk(x, &a[*i], &b[*j], &format!("{at}.{i}"), m, out);
        // Nested differences are named exactly, as long as it is clearly the same element.
        if (1..=2).contains(&(out.len() - before)) {
            return;
        }
        out.truncate(before);
    }
    for i in missing {
        out.push(Diff { path: format!("{at}.{i}"), wanted: a[i].clone(), found: Value::Null, certain: true });
    }
    for j in free {
        let n = a.len() + j;
        out.push(Diff { path: format!("{at}.{n}"), wanted: Value::Null, found: b[j].clone(), certain: true });
    }
}

/// Properties that can be set, that nobody wrote, and that AWS has a value for.
pub fn open(d: &Definition, wanted: &Value, real: &Value) -> BTreeMap<String, Value> {
    let Type::Object(fields) = d.spec.shape() else { return BTreeMap::new() };
    let tag = d.cloud.as_ref().map(|c| c.tags.property.as_str()).unwrap_or_default();
    let mut out = BTreeMap::new();
    for (k, f) in fields.iter().filter(|(k, f)| f.readable && wanted.get(k).is_none_or(|v| *v == Value::Null))
    {
        let Some(v) = real.get(k).filter(|v| **v != Value::Null) else { continue };
        let v = if k == tag {
            let t: Vec<(String, Value)> = tags(v).into_iter().filter(|(k, _)| foreign(k)).collect();
            if t.is_empty() {
                continue;
            }
            Value::map(t)
        } else {
            v.clone()
        };
        let short = v.to_json().is_ok_and(|j| j.to_string().len() <= 200);
        // A set comes back in another order every time.
        let keep = short && f.compare != Compare::Set;
        out.insert(k.clone(), if keep { v } else { Value::text(format!("#{}", digest(f.compare, &v))) });
    }
    out
}

/// Takes the links out of a spec and puts the values of other objects in. `Err`: what it waits for.
pub fn resolve(v: &Value, of: &dyn Fn(&str, &str) -> Result<Value, String>) -> Result<Value, String> {
    if let Some(l) = kermanich_model::Link::of(v) {
        let x = of(&l.from, &l.field)?;
        return match (l.suffix.is_empty(), x.as_text()) {
            (true, _) => Ok(x),
            (false, Some(t)) => Ok(Value::text(format!("{t}{}", l.suffix))),
            (false, None) => Err(format!("a text from {}", l.from)),
        };
    }
    Ok(match v {
        Value::Map(m) => Value::Map(
            m.iter().map(|(k, x)| Ok((k.clone(), resolve(x, of)?))).collect::<Result<_, String>>()?,
        ),
        Value::List(l) => Value::List(l.iter().map(|x| resolve(x, of)).collect::<Result<_, _>>()?),
        _ => v.clone(),
    })
}
