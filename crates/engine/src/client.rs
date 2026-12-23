//! Every call to AWS goes through here: budget, rights to write, signature, and errors that say
//! whether anything can have happened.
use kermanich_aws_wire::{Body, CallError, Response, Transport, failure, host, request, sign, xml, xml::Xml};
use kermanich_proto::{
    BoxFuture,
    cloud::{BudgetRequest, InCloud},
};
use serde_json::Value as Json;
use std::sync::Arc;

/// Waits until a call may be made, and takes note of "slower".
pub type Budget = Arc<dyn Fn(BudgetRequest) -> BoxFuture<'static, ()> + Send + Sync>;
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

/// Calls that change nothing. What is not listed counts as a change.
const READS: &[&str] = &[
    "cloudcontrolapi GetResource",
    "cloudcontrolapi ListResources",
    "cloudcontrolapi GetResourceRequestStatus",
    "sts GetCallerIdentity",
    "secretsmanager GetSecretValue",
    "iam SimulatePrincipalPolicy",
    "ec2 DescribeInstances",
    "rds DescribeDBInstances",
    "rds DescribeDBSnapshots",
    "rds DescribeDBInstanceAutomatedBackups",
    "rds ListTagsForResource",
    "kms DescribeKey",
    "kms ListKeyRotations",
    "tagging GetResources",
    "pricing GetProducts",
    "ce GetCostAndUsage",
    "s3 ListBucketVersions",
    "s3 ListMultipartUploads",
    "s3 GetBucketTagging",
];

pub struct Client {
    transport: Arc<dyn Transport>,
    pub clock: Clock,
    budget: Budget,
    /// Somebody has signed at least one group of the list of types that hold data. Each type is
    /// checked on its own before a write as well.
    pub reviewed: bool,
}
impl Client {
    pub fn new(transport: Arc<dyn Transport>, clock: Clock, budget: Budget, reviewed: bool) -> Client {
        Client { transport, clock, budget, reviewed }
    }
    /// Why nothing of this kind may be written here, if so: its group of the data list is not signed.
    pub fn locked_for(&self, kind: &str) -> Option<String> {
        if self.transport.is_simulation() {
            return None;
        }
        let signed = crate::decide::definition(kind).is_ok_and(|(_, c)| c.reviewed);
        (!signed).then(|| {
            format!("nobody has signed the group of {kind} in the list of types that hold data, so it is not written to a real account")
        })
    }
    /// Why nothing may be written here, if so.
    pub fn locked(&self) -> Option<&'static str> {
        let open = self.reviewed || self.transport.is_simulation();
        (!open).then_some(
            "no group of the list of types that hold data is signed, so nothing is written to a real account",
        )
    }

    pub async fn call(
        &self,
        c: &InCloud,
        service: &str,
        action: &str,
        body: Body<'_>,
    ) -> Result<Response, CallError> {
        if !READS.contains(&format!("{service} {action}").as_str()) {
            return self.once(c, service, action, &body).await;
        }
        // One lost packet is no news about an object. With thousands of readings there is always one.
        let mut pause = 200;
        loop {
            match self.once(c, service, action, &body).await {
                Err(CallError::NoAnswer(_) | CallError::Aws { status: 500.., .. }) if pause <= 3200 => {
                    tokio::time::sleep(std::time::Duration::from_millis(pause)).await
                }
                r => return r,
            }
            pause *= 4;
        }
    }
    async fn once(
        &self,
        c: &InCloud,
        service: &str,
        action: &str,
        body: &Body<'_>,
    ) -> Result<Response, CallError> {
        let no = |why: &str| Err(CallError::NotSent(why.into()));
        if !READS.contains(&format!("{service} {action}").as_str()) {
            if let Some(why) = self.locked() {
                return no(why);
            }
            if !c.manage {
                return no("this target is only observed");
            }
        }
        let Some(k) = &c.credential else { return no("nobody has lent a credential for this account") };
        if k.expires <= (self.clock)() {
            return no("the credential has expired");
        }
        let place = c.place.clone();
        let take =
            BudgetRequest::Take { place: place.clone(), api: service.into(), calls: 1, urgency: c.urgency };
        (self.budget)(take).await;
        let (host, region) = host(service, &c.place.region);
        let mut r = request(body.clone());
        r.headers.push(("host".into(), host.clone()));
        let keys = sign::Keys { id: &k.key_id, secret: k.secret.reveal(), session: k.session.reveal() };
        // The name that requests are signed for differs from the name of the address only here.
        sign::sign(&mut r, &keys, &region, service, (self.clock)());
        let a = self.transport.send(host, r).await?;
        if (200..300).contains(&a.status) {
            return Ok(a);
        }
        let e = failure(&a);
        if throttled(&e) {
            (self.budget)(BudgetRequest::Throttled { place, api: service.into() }).await;
        }
        Err(e)
    }
    /// Sends what somebody else has signed, as it is. It only ever is the question who that was (`vouch.rs`).
    pub(crate) async fn pass_on(
        &self,
        c: &InCloud,
        service: &str,
        host: String,
        r: kermanich_aws_wire::Request,
    ) -> Result<Response, CallError> {
        let (place, api) = (c.place.clone(), service.to_owned());
        (self.budget)(BudgetRequest::Take { place, api, calls: 1, urgency: c.urgency }).await;
        self.transport.send(host, r).await
    }
    pub async fn control(&self, c: &InCloud, action: &str, body: Json) -> Result<Json, CallError> {
        let target = format!("CloudApiService.{action}");
        let r = self
            .call(c, "cloudcontrolapi", action, Body::Json { target: &target, version: "1.0", body })
            .await?;
        json(&r)
    }
    pub async fn kms(&self, c: &InCloud, action: &str, body: Json) -> Result<Json, CallError> {
        let target = format!("TrentService.{action}");
        json(&self.call(c, "kms", action, Body::Json { target: &target, version: "1.1", body }).await?)
    }
    pub async fn tagged(&self, c: &InCloud, body: Json) -> Result<Json, CallError> {
        let target = "ResourceGroupsTaggingAPI_20170126.GetResources";
        json(&self.call(c, "tagging", "GetResources", Body::Json { target, version: "1.1", body }).await?)
    }
    /// A page of the public price list.
    pub async fn prices(&self, c: &InCloud, body: Json) -> Result<Json, CallError> {
        let target = "AWSPriceListService.GetProducts";
        json(&self.call(c, "pricing", "GetProducts", Body::Json { target, version: "1.1", body }).await?)
    }
    /// What the account has cost. AWS takes 0.01 dollars for each call.
    pub async fn costs(&self, c: &InCloud, body: Json) -> Result<Json, CallError> {
        let target = "AWSInsightsIndexService.GetCostAndUsage";
        json(&self.call(c, "ce", "GetCostAndUsage", Body::Json { target, version: "1.1", body }).await?)
    }
    /// The password that RDS manages for a database.
    pub async fn secret(&self, c: &InCloud, arn: &str) -> Result<Json, CallError> {
        let body = serde_json::json!({"SecretId": arn});
        let target = "secretsmanager.GetSecretValue";
        json(
            &self
                .call(c, "secretsmanager", "GetSecretValue", Body::Json { target, version: "1.1", body })
                .await?,
        )
    }
    /// Starts a function and waits for what it says.
    pub async fn invoke(&self, c: &InCloud, name: &str, body: &Json) -> Result<Json, CallError> {
        let path = format!("/2015-03-31/functions/{}/invocations", sign::encode(name, false));
        let headers = vec![("content-type".to_owned(), "application/json".to_owned())];
        let b =
            Body::Rest { method: "POST", path, query: vec![], headers, body: body.to_string().into_bytes() };
        let r = self.call(c, "lambda", "Invoke", b).await?;
        let j = json(&r)?;
        match r.header("x-amz-function-error") {
            Some(_) => Err(CallError::Aws {
                status: 200,
                code: "FunctionError".into(),
                text: j["errorMessage"].as_str().unwrap_or_default().into(),
            }),
            None => Ok(j),
        }
    }
    /// The account that the credential belongs to.
    pub async fn account(&self, c: &InCloud) -> Result<String, CallError> {
        let x = self.query(c, "sts", "GetCallerIdentity", &[]).await?;
        Ok(x.find("Account").map(|a| a.value.clone()).unwrap_or_default())
    }
    /// Services with the older format. Gives the element with the result.
    pub async fn query(
        &self,
        c: &InCloud,
        service: &str,
        action: &str,
        fields: &[(&str, &str)],
    ) -> Result<Xml, CallError> {
        let version = match service {
            "rds" => "2014-10-31",
            "sts" => "2011-06-15",
            "ec2" => "2016-11-15",
            _ => "2010-05-08",
        };
        let fields = fields.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        read_xml(&self.call(c, service, action, Body::Form { action, version, fields }).await?)
    }
    pub async fn s3(
        &self,
        c: &InCloud,
        action: &str,
        method: &str,
        path: &str,
        query: &[(&str, &str)],
        body: String,
    ) -> Result<Xml, CallError> {
        let query = query.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        let mut headers = vec![];
        if !body.is_empty() {
            headers.push(("content-type".to_owned(), "application/xml".to_owned()));
            headers.push((
                "x-amz-checksum-sha256".into(),
                base64(&sha2::Digest::finalize(<sha2::Sha256 as sha2::Digest>::new_with_prefix(&body))),
            ));
        }
        let path = sign::encode(path, true);
        let r = self
            .call(c, "s3", action, Body::Rest { method, path, query, headers, body: body.into_bytes() })
            .await?;
        if r.body.is_empty() { Ok(Xml::default()) } else { read_xml(&r) }
    }
}
fn base64(b: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in b.chunks(3) {
        let n = c.iter().enumerate().fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            out.push(if i <= c.len() { A[(n >> (18 - 6 * i)) as usize & 63] as char } else { '=' });
        }
    }
    out
}
/// Half an answer is no answer.
fn json(r: &Response) -> Result<Json, CallError> {
    serde_json::from_slice(&r.body).map_err(|e| CallError::NoAnswer(format!("the answer is no JSON: {e}")))
}
fn read_xml(r: &Response) -> Result<Xml, CallError> {
    xml::parse(&String::from_utf8_lossy(&r.body))
        .map_err(|e| CallError::NoAnswer(format!("the answer is no XML: {e}")))
}
pub fn throttled(e: &CallError) -> bool {
    let CallError::Aws { status, code, .. } = e else { return false };
    *status == 429
        || [
            "Throttling",
            "ThrottlingException",
            "ThrottledException",
            "RequestLimitExceeded",
            "TooManyRequestsException",
            "SlowDown",
        ]
        .contains(&code.as_str())
}
/// No rights, or none any more.
pub fn denied(e: &CallError) -> bool {
    let text = e.to_string();
    let code = e.code();
    code.starts_with("AccessDenied")
        || [
            "ExpiredToken",
            "ExpiredTokenException",
            "UnrecognizedClientException",
            "InvalidClientTokenId",
            "InvalidAccessKeyId",
            "InvalidCredentialsException",
            "UnauthorizedOperation",
            "AuthFailure",
        ]
        .contains(&code)
        || code == "GeneralServiceException"
            && (text.contains("AccessDenied") || text.contains("not authorized"))
}
/// AWS refused before anything happened. Everything else may have had an effect.
pub fn refused(e: &CallError) -> bool {
    matches!(e, CallError::NotSent(_))
        || matches!(e, CallError::Aws { status, .. } if (400..500).contains(status))
}

#[cfg(test)]
mod tests {
    #[test]
    fn base64_examples_of_rfc_4648() {
        for (a, b) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foobar", "Zm9vYmFy")] {
            assert_eq!(super::base64(a.as_bytes()), b);
        }
    }
}
