//! From AWS's public schemas to a type package.
pub mod data;
pub mod schema;

use data::DataList;
use kermanich_model::{Definition, Loss, Maturity, Value};
use kermanich_types::package::{self, Head, Package};
use schema::Extra;
use serde_json::Value as Json;
use std::{collections::BTreeMap, io::Read, path::Path};

/// What people and tests know about single types beyond their schemas.
pub const DATA_TYPES: &str = include_str!("../../../data-types.yaml");
const DEPTH: &str = include_str!("../../../depth.yaml");

/// All schemas by type name, from a zip file or a folder.
pub fn schemas(from: &Path) -> Result<BTreeMap<String, Json>, String> {
    let at = |e: &dyn std::fmt::Display| format!("{}: {e}", from.display());
    let mut texts = Vec::new();
    if from.is_dir() {
        for f in std::fs::read_dir(from).map_err(|e| at(&e))? {
            let p = f.map_err(|e| at(&e))?.path();
            if p.extension().is_some_and(|x| x == "json") {
                texts.push(std::fs::read_to_string(&p).map_err(|e| at(&e))?);
            }
        }
    } else {
        let f = std::fs::File::open(from).map_err(|e| format!("{}. Run schemas/fetch.sh first", at(&e)))?;
        let mut z = zip::ZipArchive::new(f).map_err(|e| at(&e))?;
        for i in 0..z.len() {
            let mut f = z.by_index(i).map_err(|e| at(&e))?;
            if f.name().ends_with(".json") {
                let mut s = String::new();
                f.read_to_string(&mut s).map_err(|e| at(&e))?;
                texts.push(s);
            }
        }
    }
    let mut out = BTreeMap::new();
    for t in texts {
        let j: Json = serde_json::from_str(&t).map_err(|e| at(&e))?;
        let name = j["typeName"].as_str().ok_or_else(|| at(&"a schema has no typeName"))?.to_owned();
        out.insert(name, j);
    }
    if out.is_empty() { Err(at(&"there are no schemas")) } else { Ok(out) }
}
/// The schemas of this checkout, or what `KERMANICH_CFN_SCHEMAS` names.
pub fn default_schemas() -> std::path::PathBuf {
    std::env::var_os("KERMANICH_CFN_SCHEMAS").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schemas/CloudformationSchema.zip"),
        Into::into,
    )
}

/// `depth.yaml`: what we know about the types that we looked at closely.
fn depth() -> Result<BTreeMap<String, Extra>, String> {
    let docs = kermanich_file::parse("depth.yaml", DEPTH.as_bytes()).map_err(|e| e.to_string())?;
    let mut out = BTreeMap::new();
    for (kind, v) in docs.first().and_then(|d| d.value.as_map()).into_iter().flatten() {
        let maturity = match v.get("maturity").and_then(Value::as_text) {
            Some("simulated") => Maturity::Simulated,
            Some("verified") => Maturity::Verified,
            _ => return Err(format!("depth.yaml: {kind} has no known maturity")),
        };
        let ops = v.get("operations").and_then(Value::as_map).into_iter().flatten();
        let ops = ops.map(|(k, l)| match l.as_text() {
            Some("nothing") => Ok((k.clone(), Loss::Nothing)),
            Some(w) => Ok((k.clone(), Loss::Named(w.into()))),
            None => Err(format!("depth.yaml: {kind}.{k} does not say what it loses")),
        });
        let operations = ops.collect::<Result<_, _>>()?;
        let usual = v.get("usual").and_then(Value::as_map).into_iter().flatten();
        let usual = usual.map(|(k, v)| (k.clone(), v.clone())).collect();
        out.insert(kind.clone(), Extra { maturity, operations, usual, ..Extra::default() });
    }
    Ok(out)
}

pub struct Built {
    pub bytes: Vec<u8>,
    /// Types that can only be read, and why.
    pub read_only: Vec<(String, String)>,
    /// Types without an entry in the list. A release must have none.
    pub missing: Vec<String>,
    pub unreviewed: u32,
    pub types: usize,
    /// Types that can be created, read and deleted.
    pub usable: usize,
}

pub fn build(
    schemas: &BTreeMap<String, Json>,
    list: &DataList,
    version: &str,
    source: &str,
) -> Result<Built, String> {
    let depth = depth()?;
    let mut all: Vec<Definition> = Vec::new();
    let mut b =
        Built { bytes: vec![], read_only: vec![], missing: vec![], unreviewed: 0, types: 0, usable: 0 };
    for (kind, j) in schemas {
        let e = list.get(kind);
        b.unreviewed += u32::from(!e.reviewed);
        if e.data == kermanich_model::HoldsData::Missing {
            b.missing.push(kind.clone());
        }
        let more = depth.get(kind).cloned().unwrap_or_default();
        let d = schema::definition(j, &Extra { data: e.data, why: e.why, ..more });
        let mut d = d.map_err(|e| format!("{kind}: {e}"))?;
        if let Some(c) = d.cloud.as_mut() {
            c.reviewed = e.reviewed;
        }
        let c = d.cloud.as_ref().expect("an imported type has it");
        if let Some(why) = &c.read_only {
            b.read_only.push((kind.clone(), why.clone()));
        }
        b.usable += usize::from(c.create.is_some() && c.read.is_some() && c.delete.is_some());
        all.push(d);
    }
    b.types = all.len();
    let head = Head {
        publisher: "aws".into(),
        version: version.into(),
        source: source.into(),
        unreviewed: b.unreviewed,
    };
    b.bytes = package::write(&head, &all);
    Ok(b)
}

/// The package of the schemas in this checkout, for tests.
pub fn test_package() -> Result<Package, String> {
    let list = DataList::parse("data-types.yaml", DATA_TYPES)?;
    let b = build(&schemas(&default_schemas())?, &list, "test", "schemas of this checkout")?;
    Package::open(b.bytes).map_err(|e| e.to_string())
}
