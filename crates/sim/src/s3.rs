//! S3: what is needed to fill, list and empty a bucket. Model: `s3/service/2006-03-01`.
use crate::{
    Answer, Call, Fail, World, fail, iam,
    types::{self, BUCKET},
};
use kermanich_aws_wire::{Request, Response, xml, xml::Xml};
use serde_json::{Map, Value as Json, json};

const SPACE: &str = "xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"";
#[derive(Clone, Debug)]
struct Version {
    key: String,
    id: String,
    /// `None`: a delete marker.
    body: Option<Vec<u8>>,
    at: u64,
}
#[derive(Clone, Debug, Default)]
pub(crate) struct Content {
    all: Vec<Version>,
    uploads: Vec<(String, String)>,
}
impl Content {
    pub fn len(&self) -> usize {
        self.all.len()
    }
}

pub(crate) fn fill(w: &mut World, at: &str, m: &mut Map<String, Json>, new: bool) -> Result<(), Fail> {
    if new {
        let n = types::hex(&mut w.rng, 16);
        let n = match m.get("BucketNamePrefix").and_then(Json::as_str) {
            Some(p) => format!("{p}{n}"),
            None => format!("cloudcontrol-{n}"),
        };
        m.entry("BucketName").or_insert(json!(n));
        let name = m["BucketName"].as_str().unwrap_or_default().to_owned();
        let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.';
        if !(3..=63).contains(&name.len()) || !name.bytes().all(plain) {
            return fail(400, "InvalidRequest", "The specified bucket is not valid. (InvalidBucketName)");
        }
        m.insert("Arn".into(), json!(format!("arn:aws:s3:::{name}")));
        m.insert("DomainName".into(), json!(format!("{name}.s3.amazonaws.com")));
        m.insert("RegionalDomainName".into(), json!(format!("{name}.s3.{at}.amazonaws.com")));
        m.insert("DualStackDomainName".into(), json!(format!("{name}.s3.dualstack.{at}.amazonaws.com")));
        m.insert("WebsiteURL".into(), json!(format!("http://{name}.s3-website.{at}.amazonaws.com")));
        w.buckets.entry(name).or_default();
    }
    // Since January 2023 every bucket is encrypted, since April 2023 closed. S3 user guide.
    for (k, v) in [
        (
            "BucketEncryption",
            json!({"ServerSideEncryptionConfiguration": [{"BucketKeyEnabled": false, "ServerSideEncryptionByDefault": {"SSEAlgorithm": "AES256"}}]}),
        ),
        (
            "PublicAccessBlockConfiguration",
            json!({"BlockPublicAcls": true, "BlockPublicPolicy": true, "IgnorePublicAcls": true, "RestrictPublicBuckets": true}),
        ),
        ("OwnershipControls", json!({"Rules": [{"ObjectOwnership": "BucketOwnerEnforced"}]})),
    ] {
        m.entry(k).or_insert(v);
    }
    Ok(())
}

pub(crate) fn put(w: &mut World, bucket: &str, key: &str, body: Vec<u8>, now: u64) -> String {
    let id = add(w, bucket, key, Some(body), now);
    id.unwrap_or_else(|| "null".into())
}
fn versioned(w: &World, bucket: &str) -> bool {
    let o = w.objects.values().find(|o| o.kind == BUCKET && o.id == bucket);
    o.is_some_and(|o| o.model["VersioningConfiguration"]["Status"] == "Enabled")
}
/// Gives the version, if the bucket keeps versions.
fn add(w: &mut World, bucket: &str, key: &str, body: Option<Vec<u8>>, at: u64) -> Option<String> {
    let keeps = versioned(w, bucket);
    let id = if keeps { types::hex(&mut w.rng, 32) } else { "null".into() };
    let c = w.buckets.entry(bucket.into()).or_default();
    if !keeps {
        c.all.retain(|v| v.key != key || v.id != "null");
        body.as_ref()?;
    }
    c.all.push(Version { key: key.into(), id: id.clone(), body, at });
    keeps.then_some(id)
}
fn parts(r: &Request) -> (String, String) {
    let p = r.path.trim_start_matches('/');
    let (b, k) = p.split_once('/').unwrap_or((p, ""));
    (crate::decode(b), crate::decode(&k.replace('+', "%2B")))
}
fn asks(r: &Request, name: &str) -> Option<String> {
    r.query.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
}
/// Name of the call as IAM and the log know it.
pub(crate) fn action(r: &Request) -> String {
    let (b, k) = parts(r);
    let has = |n: &str| asks(r, n).is_some();
    match (r.method.as_str(), b.is_empty(), k.is_empty()) {
        ("GET", true, _) => "ListAllMyBuckets",
        ("GET", _, true) if has("versions") => "ListBucketVersions",
        ("GET", _, true) if has("uploads") => "ListBucketMultipartUploads",
        ("GET", _, true) if has("versioning") => "GetBucketVersioning",
        ("GET", _, true) if has("tagging") => "GetBucketTagging",
        ("GET" | "HEAD", _, true) => "ListBucket",
        ("POST", _, true) if has("delete") => "DeleteObjectVersion",
        ("PUT", _, false) => "PutObject",
        ("GET" | "HEAD", _, false) => "GetObject",
        ("DELETE", _, false) if has("uploadId") => "AbortMultipartUpload",
        ("DELETE", _, false) if has("versionId") => "DeleteObjectVersion",
        ("DELETE", _, false) => "DeleteObject",
        ("DELETE", _, true) => "DeleteBucket",
        ("POST", _, false) if has("uploads") => "PutObject",
        _ => "Unknown",
    }
    .into()
}
fn ok(x: Option<Xml>) -> Result<Answer, Fail> {
    let body = x.map(|x| x.write().into_bytes()).unwrap_or_default();
    let status = if body.is_empty() { 204 } else { 200 };
    Ok(Answer::Raw(Response {
        status,
        headers: vec![("content-type".into(), "application/xml".into())],
        body,
    }))
}
pub(crate) fn call(w: &mut World, c: &Call) -> Result<Answer, Fail> {
    let action = action(c.request);
    iam::allow(w, c, &format!("s3:{action}"), "AccessDenied")?;
    let r = c.request;
    let (bucket, key) = parts(r);
    if action == "ListAllMyBuckets" {
        let all = w.objects.values().filter(|o| o.kind == BUCKET).map(|o| {
            Xml::new("Bucket").with([
                Xml::leaf("Name", &o.id),
                Xml::leaf("CreationDate", types::iso(o.made)),
                Xml::leaf("BucketRegion", &o.region),
            ])
        });
        return ok(Some(
            Xml::new(&format!("ListAllMyBucketsResult {SPACE}")).with([Xml::new("Buckets").with(all)]),
        ));
    }
    let Some(o) = w.objects.values().find(|o| o.kind == BUCKET && o.id == bucket).cloned() else {
        return fail(404, "NoSuchBucket", "The specified bucket does not exist");
    };
    if o.region != c.region {
        let text = format!(
            "The bucket you are attempting to access must be addressed using the specified endpoint. It is in {}",
            o.region
        );
        return fail(301, "PermanentRedirect", text);
    }
    let content = w.buckets.entry(bucket.clone()).or_default().clone();
    match action.as_str() {
        "ListBucketVersions" => {
            let size = asks(r, "max-keys").and_then(|n| n.parse().ok()).unwrap_or(1000usize).min(1000);
            // Newest first within a key.
            let mut all: Vec<(usize, Version)> = content.all.iter().cloned().enumerate().collect();
            all.sort_by(|a, b| a.1.key.cmp(&b.1.key).then(b.0.cmp(&a.0)));
            let all: Vec<Version> = all.into_iter().map(|(_, v)| v).collect();
            let from = match (asks(r, "key-marker"), asks(r, "version-id-marker")) {
                (Some(k), Some(i)) => all.iter().position(|v| v.key == k && v.id == i).map_or(0, |p| p + 1),
                (Some(k), None) => all.iter().position(|v| v.key > k).unwrap_or(all.len()),
                _ => 0,
            };
            let mut seen = String::new();
            let mut x = Xml::new(&format!("ListVersionsResult {SPACE}")).with([Xml::leaf("Name", &bucket)]);
            for v in all.iter().skip(from).take(size) {
                let latest = seen != v.key;
                seen.clone_from(&v.key);
                let e = Xml::new(if v.body.is_some() { "Version" } else { "DeleteMarker" }).with([
                    Xml::leaf("Key", &v.key),
                    Xml::leaf("VersionId", &v.id),
                    Xml::leaf("IsLatest", latest),
                    Xml::leaf("LastModified", types::iso(v.at)),
                ]);
                x.children.push(e);
            }
            let more = from + size < all.len();
            x.children.push(Xml::leaf("IsTruncated", more));
            if let Some(l) = all.get(from + size.max(1) - 1).filter(|_| more) {
                x.children.push(Xml::leaf("NextKeyMarker", &l.key));
                x.children.push(Xml::leaf("NextVersionIdMarker", &l.id));
            }
            ok(Some(x))
        }
        "ListBucketMultipartUploads" => {
            let all = content
                .uploads
                .iter()
                .map(|(k, i)| Xml::new("Upload").with([Xml::leaf("Key", k), Xml::leaf("UploadId", i)]));
            ok(Some(
                Xml::new(&format!("ListMultipartUploadsResult {SPACE}"))
                    .with(all)
                    .with([Xml::leaf("IsTruncated", false)]),
            ))
        }
        "GetBucketVersioning" => {
            let s = o.model["VersioningConfiguration"]["Status"].as_str().map(|s| Xml::leaf("Status", s));
            ok(Some(Xml::new(&format!("VersioningConfiguration {SPACE}")).with(s)))
        }
        "GetBucketTagging" => {
            let t = o.model["Tags"].as_array().cloned().unwrap_or_default();
            if t.is_empty() {
                return fail(404, "NoSuchTagSet", "The TagSet does not exist");
            }
            let t = t.iter().map(|t| {
                let x = |k: &str| Xml::leaf(k, t[k].as_str().unwrap_or_default());
                Xml::new("Tag").with([x("Key"), x("Value")])
            });
            ok(Some(Xml::new(&format!("Tagging {SPACE}")).with([Xml::new("TagSet").with(t)])))
        }
        "ListBucket" if r.method == "HEAD" => ok(None).map(|_| {
            Answer::Raw(Response {
                status: 200,
                headers: vec![("x-amz-bucket-region".into(), o.region.clone())],
                body: vec![],
            })
        }),
        "DeleteObjectVersion" if r.method == "POST" => {
            let md5 = r.header("content-md5").is_some()
                || r.headers
                    .iter()
                    .any(|(k, _)| k.starts_with("x-amz-checksum-") || k == "x-amz-sdk-checksum-algorithm");
            if !md5 {
                return fail(
                    400,
                    "InvalidRequest",
                    "Missing required header for this request: Content-MD5 OR x-amz-checksum-*",
                );
            }
            let x = xml::parse(&String::from_utf8_lossy(&r.body)).map_err(|_| Fail {
                status: 400,
                code: "MalformedXML".into(),
                text: String::new(),
            })?;
            let list: Vec<(String, String)> =
                x.all("Object").map(|o| (o.text("Key"), o.text("VersionId"))).collect();
            if list.is_empty() || list.len() > 1000 {
                return fail(400, "MalformedXML", "The XML you provided was not well-formed");
            }
            let mut out = Vec::new();
            for (k, v) in list {
                if v.is_empty() {
                    add(w, &bucket, &k, None, c.now);
                } else if let Some(b) = w.buckets.get_mut(&bucket) {
                    b.all.retain(|x| x.key != k || x.id != v);
                }
                out.push(Xml::new("Deleted").with([Xml::leaf("Key", k), Xml::leaf("VersionId", v)]));
            }
            ok(Some(Xml::new(&format!("DeleteResult {SPACE}")).with(out)))
        }
        "PutObject" if r.method == "POST" => {
            let id = types::hex(&mut w.rng, 20);
            w.buckets.entry(bucket.clone()).or_default().uploads.push((key.clone(), id.clone()));
            ok(Some(Xml::new(&format!("InitiateMultipartUploadResult {SPACE}")).with([
                Xml::leaf("Bucket", bucket),
                Xml::leaf("Key", key),
                Xml::leaf("UploadId", id),
            ])))
        }
        "PutObject" => {
            let id = put(w, &bucket, &key, r.body.clone(), c.now);
            Ok(Answer::Raw(Response {
                status: 200,
                headers: vec![("x-amz-version-id".into(), id), ("etag".into(), "\"0\"".into())],
                body: vec![],
            }))
        }
        "GetObject" => match content.all.iter().rev().find(|v| v.key == key).and_then(|v| v.body.clone()) {
            Some(body) => Ok(Answer::Raw(Response { status: 200, headers: vec![], body })),
            None => fail(404, "NoSuchKey", "The specified key does not exist."),
        },
        "AbortMultipartUpload" => {
            let id = asks(r, "uploadId").unwrap_or_default();
            w.buckets.entry(bucket).or_default().uploads.retain(|(_, i)| *i != id);
            ok(None)
        }
        "DeleteObject" => {
            add(w, &bucket, &key, None, c.now);
            ok(None)
        }
        "DeleteObjectVersion" => {
            let id = asks(r, "versionId").unwrap_or_default();
            w.buckets.entry(bucket).or_default().all.retain(|x| x.key != key || x.id != id);
            ok(None)
        }
        a => fail(400, "NotImplemented", format!("the simulation has no s3:{a}")),
    }
}
