//! CloudFormation as a person uses it: applies a file and deletes a stack. Everything happens at once, and only the
//! functions below are known. CloudFormation user guide, "Intrinsic function reference", "Conditions", "Parameters"
//! and "Update behaviors".
use crate::{Aws, World, types};
use serde_json::{Map, Value as Json, json};
use std::collections::BTreeMap;

/// Name in the file: type, place and identifier.
pub(crate) type Stack = BTreeMap<String, (String, String, String)>;

/// What a value in the file can be computed from.
struct Around<'a> {
    region: &'a str,
    given: BTreeMap<String, Json>,
    yes: BTreeMap<String, bool>,
}
/// `None`: it refers to something that is not made yet.
fn resolve(w: &World, s: &Stack, a: &Around, j: &Json) -> Option<Json> {
    let model = |name: &str| {
        let (kind, place, id) = s.get(name)?;
        Some((id, &w.real(place, kind, id)?.model))
    };
    let named = |name: &str| match name {
        "AWS::Region" => Some(json!(a.region)),
        "AWS::AccountId" => Some(json!(w.set.account)),
        _ => a.given.get(name).cloned().or_else(|| Some(json!(model(name)?.0))),
    };
    let part = |name: &str, what: &str| {
        let v = &model(name)?.1[what];
        (!v.is_null()).then(|| v.clone())
    };
    let word = |v: Json| match v {
        Json::String(t) => t,
        v => v.to_string(),
    };
    if let Json::Object(m) = j
        && m.len() == 1
        && let Some((f, v)) = m.iter().next()
        && (f == "Ref" || f.starts_with("Fn::"))
    {
        if f == "Fn::If" {
            let yes = *a.yes.get(v[0].as_str()?)?;
            return resolve(w, s, a, &v[if yes { 1 } else { 2 }]);
        }
        if f == "Ref" {
            return named(v.as_str()?);
        }
        if f == "Fn::GetAtt" {
            return part(v[0].as_str()?, v[1].as_str()?);
        }
        let v = resolve(w, s, a, v)?;
        return match f.as_str() {
            "Fn::Sub" => {
                let mut t = v.as_str()?.split("${");
                let mut out = t.next()?.to_owned();
                for p in t {
                    let (name, rest) = p.split_once('}')?;
                    let v = match name.split_once('.') {
                        Some((n, what)) => part(n, what)?,
                        None => named(name)?,
                    };
                    out += &(word(v) + rest);
                }
                Some(json!(out))
            }
            "Fn::Select" => v[1].get(v[0].as_u64()? as usize).cloned(),
            "Fn::GetAZs" => Some(json!(["a", "b", "c"].map(|z| format!("{}{z}", a.region)))),
            "Fn::Cidr" => {
                let (net, _) = v[0].as_str()?.split_once('/')?;
                let (net, bits) = (net.parse::<std::net::Ipv4Addr>().ok()?.to_bits(), v[2].as_u64()? as u32);
                let one = |n: u64| {
                    let at = std::net::Ipv4Addr::from_bits(net + ((n as u32) << bits));
                    format!("{at}/{}", 32 - bits)
                };
                Some(json!((0..v[1].as_u64()?).map(one).collect::<Vec<_>>()))
            }
            "Fn::Equals" => Some(json!(word(v[0].clone()) == word(v[1].clone()))),
            _ => None,
        };
    }
    let nothing = json!({"Ref": "AWS::NoValue"});
    let gone = |v: &Json| {
        let i = v.get("Fn::If").and_then(|i| Some((*a.yes.get(i[0].as_str()?)?, i)));
        *v == nothing || i.is_some_and(|(yes, i)| i[if yes { 1 } else { 2 }] == nothing)
    };
    Some(match j {
        Json::Object(m) => {
            let all = m.iter().filter(|(_, v)| !gone(v));
            let all = all.map(|(k, v)| Some((k.clone(), resolve(w, s, a, v)?)));
            Json::Object(all.collect::<Option<Map<_, _>>>()?)
        }
        Json::Array(l) => {
            Json::Array(l.iter().filter(|v| !gone(v)).map(|v| resolve(w, s, a, v)).collect::<Option<_>>()?)
        }
        v => v.clone(),
    })
}

impl Aws {
    /// Makes or changes everything in the file and deletes what is no longer in it.
    pub fn apply_stack(&self, region: &str, name: &str, file: &Json) -> Result<(), String> {
        self.apply_stack_with(region, name, file, &json!({})).map(drop)
    }
    /// With parameters. Gives the outputs.
    pub fn apply_stack_with(
        &self,
        region: &str,
        name: &str,
        file: &Json,
        parameters: &Json,
    ) -> Result<BTreeMap<String, String>, String> {
        self.with(|w, now| {
            let mut a = Around { region, given: BTreeMap::new(), yes: BTreeMap::new() };
            let known = file["Parameters"].as_object();
            if let Some((k, _)) = parameters
                .as_object()
                .into_iter()
                .flatten()
                .find(|p| known.is_none_or(|k| !k.contains_key(p.0)))
            {
                return Err(format!("the file has no parameter {k}"));
            }
            for (k, p) in known.into_iter().flatten() {
                let v = [&parameters[k], &p["Default"]].into_iter().find(|v| !v.is_null());
                let v = v.ok_or(format!("the parameter {k} needs a value"))?.clone();
                let word = |v: &Json| v.as_str().map_or(v.to_string(), str::to_owned);
                if p["AllowedValues"].as_array().is_some_and(|l| l.iter().all(|x| word(x) != word(&v))) {
                    return Err(format!("the parameter {k} cannot be {v}"));
                }
                a.given.insert(k.clone(), v);
            }
            for (k, c) in file["Conditions"].as_object().into_iter().flatten() {
                let v = resolve(w, &Stack::new(), &a, c).and_then(|v| v.as_bool());
                a.yes.insert(k.clone(), v.ok_or(format!("the condition {k} cannot be computed"))?);
            }
            let wanted = |r: &Json| r["Condition"].as_str().is_none_or(|c| a.yes.get(c) == Some(&true));
            let mut s = w.stacks.get(name).cloned().unwrap_or_default();
            let all = file["Resources"].as_object().ok_or("the file has no Resources")?;
            let mut left: Vec<(&String, &Json)> = all.iter().filter(|r| wanted(r.1)).collect();
            while !left.is_empty() {
                let before = left.len();
                let mut later = Vec::new();
                for (n, r) in left {
                    let kind = r["Type"].as_str().unwrap_or_default();
                    let first = &r["DependsOn"];
                    let first = first
                        .as_str()
                        .into_iter()
                        .chain(first.as_array().into_iter().flatten().filter_map(Json::as_str));
                    let ready = first.into_iter().all(|d| s.contains_key(d));
                    let Some(m) = resolve(w, &s, &a, &r["Properties"]).filter(|_| ready) else {
                        later.push((n, r));
                        continue;
                    };
                    let place = types::place(kind, region);
                    let said = |f: crate::Fail| format!("{n}: {}: {}", f.code, f.text);
                    let id = match s.get(n) {
                        Some((_, _, id)) => {
                            let id = id.clone();
                            // What only AWS sets stays.
                            let old = w.real(&place, kind, &id).map(|o| o.model.clone()).unwrap_or_default();
                            let mut new = m;
                            let given = crate::schema::top(&crate::schemas()[kind], "readOnlyProperties");
                            for k in given {
                                new[&k] = old[&k].clone();
                            }
                            w.change(&place, kind, &id, new, now).map_err(said)?;
                            id
                        }
                        None => w.create(region, kind, m, now).map_err(said)?,
                    };
                    if let Some(o) = w.real_mut(&place, kind, &id) {
                        (o.before, o.listed_from) = (None, now);
                    }
                    s.insert(n.clone(), (kind.into(), place, id));
                }
                left = later;
                if left.len() == before {
                    return Err(format!("{} refers to something that is not in the file", left[0].0));
                }
            }
            s.retain(|n, (kind, place, id)| {
                let stays = all.get(n).is_some_and(wanted);
                if !stays {
                    w.drop_object(place, kind, id, now);
                }
                stays
            });
            let outputs = file["Outputs"].as_object().into_iter().flatten().filter(|o| wanted(o.1));
            let one = |(k, o): (&String, &Json)| {
                let v =
                    resolve(w, &s, &a, &o["Value"]).ok_or(format!("the output {k} cannot be computed"))?;
                Ok((k.clone(), v.as_str().map_or(v.to_string(), str::to_owned)))
            };
            let outputs = outputs.map(one).collect::<Result<_, String>>()?;
            w.stacks.insert(name.into(), s);
            Ok(outputs)
        })
    }
    /// False: there is no such stack.
    pub fn delete_stack(&self, name: &str) -> bool {
        self.with(|w, now| {
            let s = w.stacks.remove(name);
            s.iter().flatten().for_each(|(_, (kind, place, id))| w.drop_object(place, kind, id, now));
            s.is_some()
        })
    }
}
