//! The list of types that hold data. A group counts as reviewed only with a name, a date and a seal
//! that still fits, so neither an edit nor a new type can hide behind an old review.
use kermanich_model::{HoldsData, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub data: HoldsData,
    pub why: String,
    pub reviewed: bool,
}
#[derive(Clone, Debug)]
pub struct Group {
    pub name: String,
    pub types: BTreeMap<String, (HoldsData, String)>,
    /// Who, when, and the seal that they left.
    pub review: Option<(String, String, String)>,
}
#[derive(Clone, Debug, Default)]
pub struct DataList {
    pub groups: Vec<Group>,
}
impl Group {
    pub fn seal(&self) -> String {
        let mut h = Sha256::new();
        for (t, (d, _)) in &self.types {
            h.update(format!("{t} {d:?}\n"));
        }
        h.finalize().iter().take(8).map(|b| format!("{b:02x}")).collect()
    }
    pub fn is_reviewed(&self) -> bool {
        self.review
            .as_ref()
            .is_some_and(|(by, on, seal)| !by.is_empty() && !on.is_empty() && *seal == self.seal())
    }
}
impl DataList {
    pub fn parse(file: &str, text: &str) -> Result<DataList, String> {
        let docs = kermanich_file::parse(file, text.as_bytes()).map_err(|e| e.to_string())?;
        let groups = docs.first().and_then(|d| d.value.get("groups")?.as_list().map(<[_]>::to_vec));
        let mut out = DataList::default();
        let mut seen = BTreeMap::new();
        for g in groups.ok_or_else(|| format!("{file} has no list `groups`"))? {
            let text = |v: &Value, k: &str| v.get(k).and_then(Value::as_text).map(str::to_owned);
            let name = text(&g, "name").ok_or_else(|| format!("{file}: a group has no name"))?;
            let mut types = BTreeMap::new();
            for (t, e) in g.as_map().and_then(|m| m.get("types")?.as_map()).into_iter().flatten() {
                let data = match text(e, "data").as_deref() {
                    Some("yes") => HoldsData::Yes,
                    Some("no") => HoldsData::No,
                    Some("unsure") => HoldsData::Unsure,
                    x => return Err(format!("{file}: {t} has `data: {}`", x.unwrap_or("nothing"))),
                };
                let why = text(e, "why").filter(|w| !w.is_empty());
                let why = why.ok_or_else(|| format!("{file}: {t} has no reason"))?;
                if let Some(other) = seen.insert(t.clone(), name.clone()) {
                    return Err(format!("{file}: {t} is in `{other}` and in `{name}`"));
                }
                types.insert(t.clone(), (data, why));
            }
            let r = g.get("reviewed");
            let review = r.and_then(|r| Some((text(r, "by")?, text(r, "on")?, text(r, "seal")?)));
            out.groups.push(Group { name, types, review });
        }
        Ok(out)
    }
    pub fn has(&self, kind: &str) -> bool {
        self.groups.iter().any(|g| g.types.contains_key(kind))
    }
    /// A type without an entry counts as holding data and as not reviewed. So a delete of one waits for a signature, and
    /// in a real account it is only read.
    pub fn get(&self, kind: &str) -> Entry {
        for g in &self.groups {
            if let Some((data, why)) = g.types.get(kind) {
                return Entry { data: *data, why: why.clone(), reviewed: g.is_reviewed() };
            }
        }
        Entry { data: HoldsData::Missing, why: "nobody has looked at this type".into(), reviewed: false }
    }
    /// The file with a review written into one group. Nothing else of the text changes.
    pub fn with_review(text: &str, group: &str, by: &str, on: &str) -> Result<String, String> {
        let list = DataList::parse("data-types.yaml", text)?;
        let g = list.groups.iter().find(|g| g.name == group);
        let g = g.ok_or_else(|| format!("there is no group `{group}`"))?;
        let plain = |s: &str| !s.trim().is_empty() && !s.contains(['"', '\\', '\n']);
        if !plain(by) {
            return Err("a review needs the name of a person".into());
        }
        let mut out = String::new();
        let mut inside = false;
        for l in text.lines() {
            if l.starts_with("  - name:") {
                inside = l.trim_start_matches("  - name:").trim().trim_matches('"') == group;
                out += l;
                out.push('\n');
                if inside {
                    out += &format!("    reviewed: {{by: \"{by}\", on: \"{on}\", seal: \"{}\"}}\n", g.seal());
                }
                continue;
            }
            if inside && l.starts_with("    reviewed:") {
                continue;
            }
            out += l;
            out.push('\n');
        }
        let again = DataList::parse("data-types.yaml", &out)?;
        let ok = again.groups.iter().any(|g| g.name == group && g.is_reviewed());
        if ok { Ok(out) } else { Err(format!("could not write the review of `{group}`")) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const T: &str = "# top\ngroups:\n  - name: \"unsure: x\"\n    types:\n      AWS::A::B: {data: unsure, why: \"w\"}\n  - name: \"no: x\"\n    types:\n      AWS::A::C: {data: no, why: \"w\"} # note\n";
    #[test]
    fn a_review_breaks_with_every_change_of_an_answer() {
        let l = DataList::parse("t", T).unwrap();
        assert!(!l.get("AWS::A::C").reviewed && l.get("AWS::A::C").data == HoldsData::No);
        assert!(l.get("AWS::A::X").data.counts_as_yes());
        let done = DataList::with_review(T, "no: x", "somebody", "2026-12-20").unwrap();
        assert!(done.contains("# note") && done.starts_with("# top"));
        let l = DataList::parse("t", &done).unwrap();
        assert!(l.get("AWS::A::C").reviewed && !l.get("AWS::A::B").reviewed);
        let twice = DataList::with_review(&done, "no: x", "another", "2026-12-21").unwrap();
        assert_eq!(twice.matches("reviewed:").count(), 1);
        for (a, b) in [("AWS::A::C: {data: no", "AWS::A::C: {data: yes"), ("AWS::A::C:", "AWS::A::D:")] {
            let l = DataList::parse("t", &done.replace(a, b)).unwrap();
            assert!(!l.groups[1].is_reviewed(), "{a}");
        }
        let more =
            done.replace("      AWS::A::C", "      AWS::A::E: {data: no, why: \"new\"}\n      AWS::A::C");
        assert!(!DataList::parse("t", &more).unwrap().get("AWS::A::E").reviewed);
        assert!(DataList::with_review(T, "no: x", " ", "2026-12-20").is_err());
        assert!(DataList::with_review(T, "nothing", "a", "2026-12-20").is_err());
    }
}
