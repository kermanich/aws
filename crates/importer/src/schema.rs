//! One CloudFormation schema becomes one definition. What is not understood makes the type read-only
//! and is named; nothing is guessed.
//!
//! The format: "Resource type definition schema" in the CloudFormation CLI user guide, and its
//! meta-schema `provider.definition.schema.v1.json`.
use kermanich_model::{
    Definition, Field, HoldsData, Loss, Maturity, OnChange, Type, Value,
    cloud::{Cloud, Compare, Handler, Tagging},
    definition::{Operation, Part},
};
use serde_json::{Map, Value as Json};
use std::collections::{BTreeMap, HashMap};

/// A long text. AWS refuses what is too long for it; the biggest known are templates of 1 MiB.
const TEXT: usize = 1 << 20;

/// What people decided about a type, beyond its schema.
#[derive(Clone, Debug, Default)]
pub struct Extra {
    pub data: HoldsData,
    pub why: String,
    pub maturity: Maturity,
    pub operations: BTreeMap<String, Loss>,
    /// What AWS takes when nothing is written, if the schema does not say it.
    pub usual: BTreeMap<String, Value>,
}

struct Reader<'a> {
    schema: &'a Json,
    parts: HashMap<String, Part>,
    open: Vec<String>,
    strange: Vec<String>,
}

pub fn definition(schema: &Json, extra: &Extra) -> Result<Definition, String> {
    let kind = schema["typeName"].as_str().ok_or("it has no typeName")?.to_owned();
    let mut r = Reader { schema, parts: HashMap::new(), open: vec![], strange: vec![] };
    let mut spec = r.object(schema, "");
    while let Some(name) = r.open.pop() {
        let f = r.target(&name);
        let _ = r.parts[&name].0.set(f); // Each name is opened once.
    }
    let paths = |k: &str| -> Vec<Vec<String>> {
        schema[k].as_array().into_iter().flatten().filter_map(Json::as_str).map(steps).collect()
    };
    let create_only = paths("createOnlyProperties");
    let write_only = paths("writeOnlyProperties");
    let maybe = paths("conditionalCreateOnlyProperties");
    let mut given = Vec::new();
    for p in paths("readOnlyProperties") {
        // A few schemas list a property as read-only and as settable. Then it can be written.
        if create_only.contains(&p) || write_only.contains(&p) {
            continue;
        }
        if let [top] = &p[..] {
            given.push(top.clone());
        }
        remove(&mut spec, &p);
    }
    let mut mark = |list: &[Vec<String>], what: &str, f: &dyn Fn(&mut Field)| {
        for p in list {
            if !change(&mut spec, p, f) && !given.contains(&p[0]) {
                r.strange.push(format!("{what} names `{}`, which does not exist", p.join(".")));
            }
        }
    };
    mark(&maybe, "conditionalCreateOnlyProperties", &|f| f.on_change = Some(OnChange::TryInPlace));
    mark(&create_only, "createOnlyProperties", &|f| f.on_change = Some(OnChange::Replace));
    mark(&write_only, "writeOnlyProperties", &|f| f.readable = false);
    for (p, rule) in schema["propertyTransform"].as_object().into_iter().flatten() {
        let rule = rule.as_str().unwrap_or_default();
        let p = steps(p);
        let own = format!("({})", p.last().cloned().unwrap_or_default());
        let compare = match rule {
            r if r == format!("$lowercase{own}") => Compare::Lower,
            r if r == format!("$uppercase{own}") => Compare::Upper,
            _ => Compare::Rewritten,
        };
        // A wrong path here only means that a rewritten value would be shown as different.
        change(&mut spec, &p, &|f| f.compare = compare);
    }
    let h = &schema["handlers"];
    if !h["update"].is_object() {
        spec.on_change = Some(OnChange::Replace);
    }
    for (k, v) in &extra.usual {
        if !change(&mut spec, std::slice::from_ref(k), &|f| f.usual = Some(v.clone())) {
            return Err(format!("depth.yaml names `{k}`, which does not exist"));
        }
    }
    let identifier: Vec<String> = paths("primaryIdentifier").into_iter().map(|p| p.join(".")).collect();
    for p in paths("primaryIdentifier") {
        // Some schemas let an identifier change. What has another identifier is another object.
        change(&mut spec, &p, &|f| f.on_change = Some(OnChange::Replace));
    }
    if identifier.is_empty() {
        r.strange.push("it has no primaryIdentifier".into());
    }
    let we_name_it = identifier.iter().all(|i| spec.at(i).is_some());
    let tags = tagging(schema, &spec);
    let name = identifier.first().filter(|_| identifier.len() == 1).and_then(|i| spec.at(i));
    let name_max = match name.map(Field::shape) {
        Some(Type::Text { max }) => (*max).min(63),
        _ => 63,
    };
    let operations = extra.operations.iter();
    let cloud = Cloud {
        identifier,
        given,
        we_name_it,
        tags,
        create: handler(&h["create"]),
        read: handler(&h["read"]),
        update: handler(&h["update"]),
        delete: handler(&h["delete"]),
        list: handler(&h["list"]),
        list_needs: needs(&h["list"]),
        maturity: extra.maturity,
        data: extra.data,
        data_why: extra.why.clone(),
        read_only: (!r.strange.is_empty()).then(|| r.strange.join("; ")),
        // The builder sets it from the data list.
        reviewed: false,
    };
    Ok(Definition {
        name: format!("aws/{kind}"),
        version: String::new(), // The package gives all its types one version.
        holds_data: extra.data.counts_as_yes(),
        name_max,
        about: sentence(schema["description"].as_str().unwrap_or_default()),
        spec,
        operations: operations.map(|(k, l)| (k.clone(), Operation { loss: l.clone(), since: 1 })).collect(),
        gives: vec![],
        cloud: Some(Box::new(cloud)),
    })
}

/// `/properties/A/*/B` and `/properties/A/items/properties/B` as `A`, `*`, `B`.
fn steps(p: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for s in p.trim_start_matches("/properties/").split('/') {
        match s {
            "items" if !out.is_empty() => out.push("*".into()),
            "properties" if !out.is_empty() => {}
            "" => {}
            s => out.push(s.replace("~1", "/").replace("~0", "~")),
        }
    }
    out
}
fn handler(j: &Json) -> Option<Handler> {
    let j = j.as_object()?;
    let permissions = j.get("permissions").and_then(Json::as_array).into_iter().flatten();
    Some(Handler {
        permissions: permissions.filter_map(Json::as_str).map(str::to_owned).collect(),
        minutes: j.get("timeoutInMinutes").and_then(Json::as_u64).unwrap_or(0) as u32,
    })
}
/// Properties that a list handler asks for. Some schemas hide them in alternatives; then the first counts.
fn needs(list: &Json) -> Vec<String> {
    let s = &list["handlerSchema"];
    let names = |j: &Json| -> Vec<String> {
        j["required"].as_array().into_iter().flatten().filter_map(Json::as_str).map(str::to_owned).collect()
    };
    let mut out = names(s);
    if out.is_empty() {
        out = ["oneOf", "anyOf", "allOf"]
            .iter()
            .map(|k| names(&s[*k][0]))
            .find(|n| !n.is_empty())
            .unwrap_or(out);
    }
    out
}
fn tagging(schema: &Json, spec: &Field) -> Tagging {
    let t = &schema["tagging"];
    let yes = |k: &str| t[k].as_bool().unwrap_or(true);
    if !yes("taggable") || t.is_null() && schema["taggable"].as_bool() == Some(false) {
        return Tagging::default();
    }
    let property = steps(t["tagProperty"].as_str().unwrap_or("/properties/Tags"));
    let [property] = &property[..] else { return Tagging::default() };
    let as_map = match spec.at(property).map(Field::shape) {
        Some(Type::Map(_)) => true,
        Some(Type::List(f)) => match f.shape() {
            Type::Object(m) if m.contains_key("Key") && m.contains_key("Value") => false,
            _ => return Tagging::default(),
        },
        _ => return Tagging::default(),
    };
    Tagging {
        property: property.clone(),
        on_create: yes("tagOnCreate"),
        updatable: yes("tagUpdatable"),
        as_map,
    }
}
fn sentence(s: &str) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let end = s.find(". ").map_or(s.len(), |i| i + 1);
    let mut s = s[..end].to_owned();
    if let Some((cut, _)) = s.char_indices().nth(140) {
        s.truncate(cut);
        s.push('…');
    }
    s
}

impl Reader<'_> {
    /// What a `$ref` points to.
    fn target(&mut self, name: &str) -> Field {
        let mut j = self.schema;
        for p in name.trim_start_matches("#/").split('/') {
            j = &j[p.replace("~1", "/").as_str()];
        }
        if j.is_null() {
            self.strange.push(format!("`{name}` is missing"));
            return Field::default();
        }
        self.field(&j.clone(), name)
    }
    fn part(&mut self, name: &str) -> Field {
        if !self.parts.contains_key(name) {
            self.parts.insert(name.into(), Part::default());
            self.open.push(name.into());
        }
        Field { ty: Type::Shared(self.parts[name].clone()), links: true, ..Field::default() }
    }
    fn field(&mut self, j: &Json, at: &str) -> Field {
        let Some(m) = j.as_object() else {
            self.strange.push(format!("{at} is not described"));
            return Field::default();
        };
        let about = sentence(m.get("description").and_then(Json::as_str).unwrap_or_default());
        if let Some(r) = m.get("$ref").and_then(Json::as_str) {
            return Field { about, ..self.part(r) };
        }
        let mut f = Field { about, links: true, ..self.plain(m, at) };
        f.usual = m.get("default").filter(|d| !d.is_null()).map(Value::from_json);
        let name = at.rsplit('/').next().unwrap_or_default();
        let document = ["Policy", "Document", "Template", "Definition", "PolicyText", "Body"];
        if matches!(f.ty, Type::Any)
            || matches!(f.ty, Type::Text { .. }) && document.iter().any(|d| name.ends_with(d))
        {
            f.compare = Compare::Document;
        }
        if m.get("insertionOrder").and_then(Json::as_bool) == Some(false) && matches!(f.ty, Type::List(_)) {
            f.compare = Compare::Set;
        }
        f
    }
    fn plain(&mut self, m: &Map<String, Json>, at: &str) -> Field {
        let ty = |ty| Field { ty, ..Field::default() };
        let int = |k: &str, d: i64| m.get(k).and_then(Json::as_i64).unwrap_or(d);
        let objects = m.contains_key("properties") || m.contains_key("patternProperties");
        match m.get("type") {
            Some(Json::String(t)) => match t.as_str() {
                "string" => ty(match m.get("enum").and_then(Json::as_array) {
                    Some(e) if e.iter().all(Json::is_string) => {
                        Type::Enum(e.iter().filter_map(Json::as_str).map(str::to_owned).collect())
                    }
                    // `maxLength` counts characters and we count bytes, up to four for each.
                    _ => Type::Text {
                        max: m
                            .get("maxLength")
                            .and_then(Json::as_u64)
                            .map_or(TEXT, |n| (n as usize).saturating_mul(4)),
                    },
                }),
                "boolean" => ty(Type::Bool),
                "integer" => ty(Type::Int { min: int("minimum", i64::MIN), max: int("maximum", i64::MAX) }),
                "number" => ty(Type::Number),
                "array" => {
                    let of = match m.get("items") {
                        Some(i) if i.is_object() => self.field(i, &format!("{at}/items")),
                        _ => Field { links: true, ..Field::default() },
                    };
                    ty(Type::List(Box::new(of)))
                }
                "object" => self.object(&Json::Object(m.clone()), at),
                t => {
                    self.strange.push(format!("{at} has the type `{t}`"));
                    Field::default()
                }
            },
            // Several types, such as a policy as text or as data.
            Some(Json::Array(_)) => Field::default(),
            None if objects => self.object(&Json::Object(m.clone()), at),
            None => {
                // Alternatives: their fields together, and AWS checks which go with each other.
                let all: Vec<&Json> = ["oneOf", "anyOf", "allOf"]
                    .iter()
                    .filter_map(|k| m.get(*k)?.as_array())
                    .flatten()
                    .collect();
                let fields = all.iter().all(|a| a["properties"].is_object());
                if !all.is_empty() && fields {
                    self.object(&Json::Object(m.clone()), at)
                } else {
                    Field::default() // Without any type, everything is allowed.
                }
            }
            Some(_) => {
                self.strange.push(format!("{at} has a type that is no text"));
                Field::default()
            }
        }
    }
    fn object(&mut self, j: &Json, at: &str) -> Field {
        let empty = Map::new();
        let mut all: Vec<(&String, &Json)> = j["properties"].as_object().unwrap_or(&empty).iter().collect();
        for k in ["oneOf", "anyOf", "allOf"] {
            for a in j[k].as_array().into_iter().flatten() {
                let more = a["properties"].as_object().unwrap_or(&empty).iter();
                // A branch often repeats a name only to restrict it.
                all.extend(more.filter(|(_, v)| v.get("type").is_some() || v.get("$ref").is_some()));
            }
        }
        if all.is_empty() {
            let of = j["patternProperties"].as_object().and_then(|m| m.values().next());
            let of = of.or_else(|| Some(&j["additionalProperties"]).filter(|a| a.is_object()));
            let ty = match of.filter(|o| o.as_object().is_some_and(|m| !m.is_empty())) {
                Some(o) => Type::Map(Box::new(self.field(&o.clone(), &format!("{at}/*")))),
                None => Type::Any,
            };
            return Field { ty, ..Field::default() };
        }
        let required: Vec<&str> =
            j["required"].as_array().into_iter().flatten().filter_map(Json::as_str).collect();
        let mut fields = BTreeMap::new();
        for (i, (k, v)) in all.into_iter().enumerate() {
            if !fields.contains_key(k) {
                let f = self.field(v, &format!("{at}/{k}"));
                fields.insert(
                    k.clone(),
                    Field { required: required.contains(&k.as_str()), order: i as u32, ..f },
                );
            }
        }
        Field { ty: Type::Object(fields), ..Field::default() }
    }
}

/// Changes the description of one path. A shared part on the way is copied first, so that other
/// places that use it stay as they are.
fn change(f: &mut Field, path: &[String], how: &dyn Fn(&mut Field)) -> bool {
    let Some((first, rest)) = path.split_first() else {
        how(f);
        return true;
    };
    own(f);
    let inner = match &mut f.ty {
        Type::Object(m) => m.get_mut(first),
        Type::List(i) | Type::Map(i) if first == "*" => Some(&mut **i),
        // Some schemas leave the star out.
        Type::List(i) | Type::Map(i) => return change(i, path, how),
        _ => None,
    };
    inner.is_some_and(|i| change(i, rest, how))
}
fn own(f: &mut Field) {
    while let Type::Shared(p) = &f.ty {
        let Some(inner) = p.0.get() else { return };
        // What a use says itself goes before what the shared description says.
        let compare = if f.compare == Compare::Exact { inner.compare } else { f.compare };
        (f.ty, f.compare) = (inner.ty.clone(), compare);
    }
}
fn remove(f: &mut Field, path: &[String]) {
    let Some((last, way)) = path.split_last() else { return };
    change(f, way, &|f| {
        own(f);
        match &mut f.ty {
            Type::Object(m) => {
                m.remove(last);
            }
            Type::List(i) | Type::Map(i) => {
                own(i);
                if let Type::Object(m) = &mut i.ty {
                    m.remove(last);
                }
            }
            _ => {}
        }
    });
}
