//! The engine for AWS. `decide` is pure, `act` changes one object, `look` reads whole accounts.
//! Everything goes through `client`, which refuses to write to a real account until a person has
//! reviewed the list of types that hold data.
pub mod act;
pub mod client;
pub mod compare;
pub mod decide;
pub mod depth;
pub mod look;
pub mod price;
mod vouch;

use client::{Budget, Client, Clock};
use kermanich_aws_wire::Transport;
use kermanich_model::{Object, PlanLine};
use kermanich_proto::{
    BoxFuture, Fault,
    cloud::{AdoptRequest, AdoptResult, Bill, Inventory, Look, MissingRight, Price, Quote},
    engine::{Engine, Found, Manifest, Next, Outcome, Perform, PlanInput, Reading, Subject, TypeInfo},
    proof::{Vouch, Vouched},
};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};

pub struct Aws {
    pub client: Client,
    /// At most this many of each kind that costs money by the hour.
    most: usize,
    /// Held while one more of them is made.
    places: tokio::sync::Mutex<()>,
    /// Tokens of creates that were sent, and names that a list may not show yet. Only to save calls
    /// and money: after a restart the list itself is asked.
    known: Mutex<HashSet<String>>,
    recent: Mutex<Vec<(String, String, u64)>>,
    /// How many tokens of one intent have been used up. After a restart they are walked through again.
    rounds: Mutex<HashMap<String, u32>>,
    /// By token: what a search has read and what is not ours. A search that was cut off goes on there.
    foreign: Mutex<HashMap<String, HashSet<String>>>,
}
impl Aws {
    pub fn new(transport: Arc<dyn Transport>, clock: Clock, budget: Budget, most: usize) -> Aws {
        // Something may be written once a group is signed. Which types, says each type itself.
        let reviewed = kermanich_types::package("aws")
            .is_some_and(|p| p.kinds().any(|k| decide::definition(k).is_ok_and(|(_, c)| c.reviewed)));
        Aws {
            client: Client::new(transport, clock, budget, reviewed),
            most,
            places: tokio::sync::Mutex::new(()),
            known: Mutex::default(),
            recent: Mutex::default(),
            rounds: Mutex::default(),
            foreign: Mutex::default(),
        }
    }
}
impl Engine for Aws {
    fn describe(&self) -> Manifest {
        let kinds: Vec<String> = kermanich_types::package("aws")
            .map(|p| p.kinds().map(str::to_owned).collect())
            .unwrap_or_default();
        let types = kinds
            .into_iter()
            .filter_map(|kind| {
                let (d, c) = decide::definition(&kind).ok()?;
                c.read.as_ref()?;
                let minutes = [&c.create, &c.update, &c.delete]
                    .into_iter()
                    .flatten()
                    .map(|h| h.minutes)
                    .max()
                    .unwrap_or(0);
                let (longest, lag) = depth::times(&kind, minutes);
                let classes = if d.holds_data { vec!["holds-data".into()] } else { vec![] };
                Some(TypeInfo {
                    kind,
                    classes,
                    longest_call_seconds: longest,
                    listing_delay_seconds: lag,
                    maturity: Some(c.maturity),
                })
            })
            .collect();
        Manifest {
            name: "aws".into(),
            version: kermanich_proto::version::NAME.into(),
            types,
            child_kinds: vec![],
            needs_network: true,
            in_cloud: true,
            program: kermanich_proto::version::Program::this(),
        }
    }
    fn check(&self, o: &Object) -> Vec<Fault> {
        decide::check(o)
    }
    fn next(&self, s: &Subject) -> Next {
        decide::next(s)
    }
    fn read<'a>(&'a self, s: &'a Subject) -> BoxFuture<'a, Reading> {
        Box::pin(self.reading(s))
    }
    fn plan<'a>(&'a self, i: &'a PlanInput) -> BoxFuture<'a, Result<Vec<PlanLine>, Fault>> {
        Box::pin(async { decide::plan(i.before.as_ref(), i.after.as_ref()) })
    }
    fn perform<'a>(&'a self, p: &'a Perform) -> BoxFuture<'a, Outcome> {
        Box::pin(self.act(p))
    }
    fn find<'a>(&'a self, p: &'a Perform) -> BoxFuture<'a, Result<Vec<Found>, Fault>> {
        Box::pin(Aws::find(self, p))
    }
    fn list<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<Vec<Found>, Fault>> {
        let f = Fault::new("CannotList", "objects live in accounts, and this question names none");
        Box::pin(async { Err(f.fix("ask `marked` with an account")) })
    }
    fn marked<'a>(&'a self, l: &'a Look) -> BoxFuture<'a, Result<Vec<Found>, Fault>> {
        Box::pin(Aws::marked(self, l))
    }
    fn inventory<'a>(&'a self, l: &'a Look) -> BoxFuture<'a, Result<Inventory, Fault>> {
        Box::pin(Aws::inventory(self, l))
    }
    fn adopt<'a>(&'a self, a: &'a AdoptRequest) -> BoxFuture<'a, Result<AdoptResult, Fault>> {
        Box::pin(Aws::adopt(self, a))
    }
    fn rights<'a>(&'a self, l: &'a Look) -> BoxFuture<'a, Result<Vec<MissingRight>, Fault>> {
        Box::pin(Aws::rights(self, l))
    }
    fn prices<'a>(&'a self, q: &'a Quote) -> BoxFuture<'a, Result<Vec<Price>, Fault>> {
        Box::pin(Aws::prices(self, q))
    }
    fn vouch<'a>(&'a self, v: &'a Vouch) -> BoxFuture<'a, Vouched> {
        Box::pin(Aws::vouch(self, v))
    }
    fn bill<'a>(&'a self, l: &'a Look, days: u32) -> BoxFuture<'a, Result<Bill, Fault>> {
        Box::pin(Aws::bill(self, l, days))
    }
}
