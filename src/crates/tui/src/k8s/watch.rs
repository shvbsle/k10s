//! Watch a resource into a reflector store and tell the owning view when it
//! changed. The view reads the store; the task never touches view state.

use std::fmt::Debug;
use std::time::Duration;

use futures::StreamExt;
use kube::Resource;
use kube::api::Api;
use kube::runtime::reflector::{self, Store};
use kube::runtime::watcher::{self, Event};
use kube::runtime::{WatchStreamExt, reflector as reflect_stream};
use serde::de::DeserializeOwned;

use crate::view::{Tasks, ViewTx};

/// Sent to the view that owns the watch.
#[derive(Debug)]
pub enum WatchMsg {
    /// The store contents changed (or the initial list finished).
    Changed,
    Error(String),
}

/// Rebuilds are coalesced to at most this often, so a busy cluster can't
/// make the UI rebuild rows on every single event.
const COALESCE: Duration = Duration::from_millis(150);

pub fn reflect<K>(api: Api<K>, config: watcher::Config, tx: ViewTx, tasks: &mut Tasks) -> Store<K>
where
    K: Resource<DynamicType = ()> + Clone + DeserializeOwned + Debug + Send + Sync + 'static,
{
    reflect_dyn(api, config, (), tx, tasks)
}

/// [`reflect`] for dynamically typed objects (`DynamicObject` + `ApiResource`).
pub fn reflect_dyn<K>(
    api: Api<K>,
    config: watcher::Config,
    dyntype: K::DynamicType,
    tx: ViewTx,
    tasks: &mut Tasks,
) -> Store<K>
where
    K: Resource + Clone + DeserializeOwned + Debug + Send + Sync + 'static,
    K::DynamicType: Clone + Eq + std::hash::Hash + Send + Sync,
{
    let writer = reflector::store::Writer::new(dyntype);
    let reader = writer.as_reader();
    tasks.spawn(async move {
        let stream = reflect_stream(writer, watcher::watcher(api, config).default_backoff());
        futures::pin_mut!(stream);
        let mut tick = tokio::time::interval(COALESCE);
        let mut dirty = false;
        loop {
            tokio::select! {
                ev = stream.next() => match ev {
                    None => break,
                    // Initial list: wait for InitDone so a 5k-pod cluster
                    // produces one rebuild, not five thousand.
                    Some(Ok(Event::Init | Event::InitApply(_))) => {}
                    Some(Ok(_)) => dirty = true,
                    Some(Err(e)) => {
                        if !tx.send(WatchMsg::Error(e.to_string())) {
                            break;
                        }
                    }
                },
                _ = tick.tick(), if dirty => {
                    dirty = false;
                    if !tx.send(WatchMsg::Changed) {
                        break;
                    }
                }
            }
        }
    });
    reader
}

/// `Api::namespaced` when a namespace is set, `Api::all` otherwise.
pub fn api<K>(client: &kube::Client, namespace: Option<&str>) -> Api<K>
where
    K: Resource<DynamicType = (), Scope = k8s_openapi::NamespaceResourceScope>,
{
    match namespace {
        Some(ns) => Api::namespaced(client.clone(), ns),
        None => Api::all(client.clone()),
    }
}
