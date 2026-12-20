//! Checks a model against the raw schema of its type, as Cloud Control does before it calls the
//! service, and finds the paths that a schema names. Written apart from the importer on purpose.
use serde_json::{Map, Value as Json};

pub fn resolve<'a>(root: &'a Json, mut j: &'a Json) -> &'a Json {
    while let Some(r) = j["$ref"].as_str() {
        let to = r.trim_start_matches("#/").split('/').fold(root, |j, s| &j[s.replace("~1", "/").as_str()]);
        if to.is_null() {
            return &Json::Null;
        }
        j = to;
    }
    j
}
pub fn check(root: &Json, j: &Json, v: &Json, at: &str) -> Result<(), String> {
    let j = resolve(root, j);
    let kind = |t: &str| match t {
        "string" => v.is_string(),
        "boolean" => v.is_boolean(),
        "integer" => v.is_i64() || v.is_u64(),
        "number" => v.is_number(),
        "array" => v.is_array(),
        "object" => v.is_object(),
        _ => true,
    };
    let fits = match &j["type"] {
        Json::String(t) => kind(t),
        Json::Array(a) => a.iter().filter_map(Json::as_str).any(kind),
        _ => true,
    };
    if !fits {
        return Err(format!("#{at}: expected type: {}, found: {v}", j["type"]));
    }
    if let Some(e) = j["enum"].as_array().filter(|e| !e.contains(v)) {
        return Err(format!("#{at}: {v} is not a valid enum value {}", Json::Array(e.clone())));
    }
    if let Some(s) = v.as_str() {
        let n = s.chars().count() as u64;
        if j["maxLength"].as_u64().is_some_and(|m| n > m) || j["minLength"].as_u64().is_some_and(|m| n < m) {
            return Err(format!("#{at}: the length {n} is not allowed"));
        }
    }
    if let Some(n) = v.as_f64()
        && (j["minimum"].as_f64().is_some_and(|m| n < m) || j["maximum"].as_f64().is_some_and(|m| n > m))
    {
        return Err(format!("#{at}: {v} is out of range"));
    }
    if let (Some(a), true) = (v.as_array(), j["items"].is_object()) {
        for (i, x) in a.iter().enumerate() {
            check(root, &j["items"], x, &format!("{at}/{i}"))?;
        }
    }
    if let (Some(m), Some(p)) = (v.as_object(), j["properties"].as_object()) {
        for (k, x) in m {
            match p.get(k) {
                Some(f) => check(root, f, x, &format!("{at}/{k}"))?,
                None if j["additionalProperties"] == false => {
                    return Err(format!("#{at}: extraneous key [{k}] is not permitted"));
                }
                None => {}
            }
        }
        for r in j["required"].as_array().into_iter().flatten().filter_map(Json::as_str) {
            if !m.contains_key(r) {
                return Err(format!("#{at}: required key [{r}] not found"));
            }
        }
    }
    Ok(())
}
/// `/properties/A/*/B` as `A`, `*`, `B`.
pub fn paths(schema: &Json, list: &str) -> Vec<Vec<String>> {
    let all = schema[list].as_array().into_iter().flatten().filter_map(Json::as_str);
    all.map(|p| p.trim_start_matches("/properties/").split('/').map(str::to_owned).collect()).collect()
}
pub fn top(schema: &Json, list: &str) -> Vec<String> {
    paths(schema, list).into_iter().filter(|p| p.len() == 1).map(|mut p| p.remove(0)).collect()
}
/// Takes one path out of a model. `*` means every element.
pub fn strip(v: &mut Json, path: &[String]) {
    match (path, v) {
        ([last], Json::Object(m)) => {
            m.remove(last);
        }
        ([star, rest @ ..], Json::Array(a)) if star == "*" => a.iter_mut().for_each(|x| strip(x, rest)),
        ([first, rest @ ..], Json::Object(m)) => {
            if let Some(x) = m.get_mut(first) {
                strip(x, rest);
            }
        }
        _ => {}
    }
}
/// All values at a path.
pub fn at<'a>(v: &'a Json, path: &[String]) -> Vec<&'a Json> {
    match (path, v) {
        ([], v) => vec![v],
        ([star, rest @ ..], Json::Array(a)) if star == "*" => a.iter().flat_map(|x| at(x, rest)).collect(),
        ([first, rest @ ..], Json::Object(m)) => m.get(first).map(|x| at(x, rest)).unwrap_or_default(),
        _ => vec![],
    }
}
/// Fills in what the schema gives as the usual value, only at the top.
pub fn usual(schema: &Json, m: &mut Map<String, Json>) {
    let write_only = top(schema, "writeOnlyProperties");
    for (k, f) in schema["properties"].as_object().into_iter().flatten() {
        let d = &resolve(schema, f)["default"];
        if !d.is_null() && !m.contains_key(k) && !write_only.contains(k) {
            m.insert(k.clone(), d.clone());
        }
    }
}
