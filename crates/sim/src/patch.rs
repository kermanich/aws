//! JSON Patch, RFC 6902: all six operations, applied in order, all or nothing.
use serde_json::Value as Json;

fn steps(p: &str) -> Result<Vec<String>, String> {
    if p.is_empty() {
        return Ok(vec![]);
    }
    // AWS's own example also writes a path without the first slash.
    let p = p.strip_prefix('/').unwrap_or(p);
    Ok(p.split('/').map(|s| s.replace("~1", "/").replace("~0", "~")).collect())
}
fn get<'a>(j: &'a Json, path: &[String]) -> Option<&'a Json> {
    path.iter().try_fold(j, |j, s| match j {
        Json::Object(m) => m.get(s),
        Json::Array(a) => a.get(s.parse::<usize>().ok()?),
        _ => None,
    })
}
fn parent<'a>(j: &'a mut Json, path: &[String]) -> Option<&'a mut Json> {
    path[..path.len() - 1].iter().try_fold(j, |j, s| match j {
        Json::Object(m) => m.get_mut(s),
        Json::Array(a) => a.get_mut(s.parse::<usize>().ok()?),
        _ => None,
    })
}
fn add(j: &mut Json, path: &[String], v: Json) -> Option<()> {
    let Some(last) = path.last() else {
        *j = v;
        return Some(());
    };
    match parent(j, path)? {
        Json::Object(m) => {
            m.insert(last.clone(), v);
        }
        Json::Array(a) if last == "-" => a.push(v),
        Json::Array(a) => {
            let i = last.parse::<usize>().ok().filter(|i| *i <= a.len())?;
            a.insert(i, v);
        }
        _ => return None,
    }
    Some(())
}
fn remove(j: &mut Json, path: &[String]) -> Option<Json> {
    let last = path.last()?;
    match parent(j, path)? {
        Json::Object(m) => m.remove(last),
        Json::Array(a) => last.parse::<usize>().ok().filter(|i| *i < a.len()).map(|i| a.remove(i)),
        _ => None,
    }
}

pub fn apply(to: &Json, patch: &Json) -> Result<Json, String> {
    let mut j = to.clone();
    for (n, p) in patch.as_array().ok_or("the patch is no list")?.iter().enumerate() {
        let path = p["path"].as_str().ok_or("an operation has no path")?;
        let bad = || format!("operation {n} on `{path}` does not fit the current state");
        let at = steps(path)?;
        let value = || p.get("value").cloned().ok_or("an operation has no value");
        let from = || -> Result<Vec<String>, String> {
            steps(p["from"].as_str().ok_or("an operation has no `from`")?)
        };
        match p["op"].as_str().unwrap_or_default() {
            "add" => add(&mut j, &at, value()?).ok_or_else(bad)?,
            "remove" => drop(remove(&mut j, &at).ok_or_else(bad)?),
            "replace" => {
                get(&j, &at).ok_or_else(bad)?;
                if !at.is_empty() {
                    remove(&mut j, &at).ok_or_else(bad)?;
                }
                add(&mut j, &at, value()?).ok_or_else(bad)?;
            }
            "test" => {
                if get(&j, &at) != Some(&value()?) {
                    return Err(format!("the test of `{path}` failed"));
                }
            }
            "move" => {
                let v = remove(&mut j, &from()?).ok_or_else(bad)?;
                add(&mut j, &at, v).ok_or_else(bad)?;
            }
            "copy" => {
                let v = get(&j, &from()?).cloned().ok_or_else(bad)?;
                add(&mut j, &at, v).ok_or_else(bad)?;
            }
            o => return Err(format!("`{o}` is no operation")),
        }
    }
    Ok(j)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    /// Examples from appendix A of RFC 6902.
    #[test]
    fn examples_of_the_rfc() {
        let ok = |a: Json, p: Json, b: Json| assert_eq!(apply(&a, &p).unwrap(), b);
        ok(
            json!({"foo": "bar"}),
            json!([{"op": "add", "path": "/baz", "value": "qux"}]),
            json!({"baz": "qux", "foo": "bar"}),
        );
        ok(
            json!({"foo": ["bar", "baz"]}),
            json!([{"op": "add", "path": "/foo/1", "value": "qux"}]),
            json!({"foo": ["bar", "qux", "baz"]}),
        );
        ok(
            json!({"foo": ["bar", "qux", "baz"]}),
            json!([{"op": "remove", "path": "/foo/1"}]),
            json!({"foo": ["bar", "baz"]}),
        );
        ok(
            json!({"foo": ["all", "grass", "cows", "eat"]}),
            json!([{"op": "move", "from": "/foo/1", "path": "/foo/3"}]),
            json!({"foo": ["all", "cows", "eat", "grass"]}),
        );
        ok(
            json!({"/": 9, "~1": 10}),
            json!([{"op": "test", "path": "/~01", "value": 10}]),
            json!({"/": 9, "~1": 10}),
        );
        ok(
            json!({"foo": ["bar"]}),
            json!([{"op": "add", "path": "/foo/-", "value": ["abc", "def"]}]),
            json!({"foo": ["bar", ["abc", "def"]]}),
        );
        for p in [
            json!([{"op": "test", "path": "/baz", "value": "bar"}]),
            json!([{"op": "replace", "path": "/nothing", "value": 1}]),
            json!([{"op": "remove", "path": "/nothing"}]),
            json!([{"op": "add", "path": "/a/b", "value": 1}]),
        ] {
            assert!(apply(&json!({"baz": "qux"}), &p).is_err(), "{p}");
        }
    }
}
