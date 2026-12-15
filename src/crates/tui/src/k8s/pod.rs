//! Pod status the way `kubectl get pods` prints it.

use k8s_openapi::api::core::v1::Pod;

/// The STATUS column: `Running`, `CrashLoopBackOff`, `Init:1/3`,
/// `Terminating`, `Completed`, `OOMKilled`, ...
pub fn status(pod: &Pod) -> String {
    let st = pod.status.as_ref();
    let mut reason = st
        .and_then(|s| s.reason.clone())
        .or_else(|| st.and_then(|s| s.phase.clone()))
        .unwrap_or_else(|| "Unknown".into());

    let init_statuses = st
        .and_then(|s| s.init_container_statuses.as_deref())
        .unwrap_or_default();
    let n_init = pod
        .spec
        .as_ref()
        .and_then(|s| s.init_containers.as_ref())
        .map_or(0, Vec::len);
    let mut initializing = false;
    for (i, cs) in init_statuses.iter().enumerate() {
        let state = cs.state.as_ref();
        if let Some(t) = state.and_then(|s| s.terminated.as_ref()) {
            if t.exit_code == 0 {
                continue;
            }
            reason = match &t.reason {
                Some(r) if !r.is_empty() => format!("Init:{r}"),
                _ if t.signal.unwrap_or(0) != 0 => format!("Init:Signal:{}", t.signal.unwrap_or(0)),
                _ => format!("Init:ExitCode:{}", t.exit_code),
            };
        } else if let Some(r) = state
            .and_then(|s| s.waiting.as_ref())
            .and_then(|w| w.reason.as_deref())
            .filter(|r| !r.is_empty() && *r != "PodInitializing")
        {
            reason = format!("Init:{r}");
        } else {
            // Restartable (sidecar) init containers that are running count as done.
            if cs.started == Some(true) && state.and_then(|s| s.running.as_ref()).is_some() {
                continue;
            }
            reason = format!("Init:{i}/{n_init}");
        }
        initializing = true;
        break;
    }

    if !initializing {
        let mut has_running = false;
        for cs in st
            .and_then(|s| s.container_statuses.as_deref())
            .unwrap_or_default()
            .iter()
            .rev()
        {
            let state = cs.state.as_ref();
            if let Some(r) = state
                .and_then(|s| s.waiting.as_ref())
                .and_then(|w| w.reason.as_ref())
            {
                reason = r.clone();
            } else if let Some(t) = state.and_then(|s| s.terminated.as_ref()) {
                reason = match &t.reason {
                    Some(r) if !r.is_empty() => r.clone(),
                    _ if t.signal.unwrap_or(0) != 0 => format!("Signal:{}", t.signal.unwrap_or(0)),
                    _ => format!("ExitCode:{}", t.exit_code),
                };
            } else if state.and_then(|s| s.running.as_ref()).is_some() && cs.ready {
                has_running = true;
            }
        }
        if reason == "Completed" && has_running {
            let ready = st
                .and_then(|s| s.conditions.as_ref())
                .and_then(|c| c.iter().find(|c| c.type_ == "Ready"))
                .is_some_and(|c| c.status == "True");
            reason = if ready { "Running" } else { "NotReady" }.into();
        }
    }

    if pod.metadata.deletion_timestamp.is_some() {
        reason = if st.and_then(|s| s.reason.as_deref()) == Some("NodeLost") {
            "Unknown".into()
        } else {
            "Terminating".into()
        };
    }
    reason
}

/// Rough health bucket for colouring a status string.
pub fn health(status: &str) -> Health {
    match status {
        "Running" | "Completed" | "Succeeded" => Health::Ok,
        "Pending" | "ContainerCreating" | "PodInitializing" | "Terminating" | "NotReady" => {
            Health::Pending
        }
        s if s.starts_with("Init:") && s[5..].contains('/') => Health::Pending,
        _ => Health::Bad,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Health {
    Ok,
    Pending,
    Bad,
}

/// (ready containers, total containers).
pub fn ready(pod: &Pod) -> (usize, usize) {
    let total = pod.spec.as_ref().map_or(0, |s| s.containers.len());
    let ready = pod
        .status
        .as_ref()
        .and_then(|s| s.container_statuses.as_ref())
        .map_or(0, |cs| cs.iter().filter(|c| c.ready).count());
    (ready, total)
}

pub fn restarts(pod: &Pod) -> i32 {
    pod.status
        .as_ref()
        .and_then(|s| s.container_statuses.as_ref())
        .map_or(0, |cs| cs.iter().map(|c| c.restart_count).sum())
}

/// Container names, honouring `kubectl.kubernetes.io/default-container`
/// by putting it first.
pub fn containers(pod: &Pod) -> Vec<String> {
    let mut names: Vec<String> = pod
        .spec
        .as_ref()
        .map(|s| s.containers.iter().map(|c| c.name.clone()).collect())
        .unwrap_or_default();
    let default = pod
        .metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get("kubectl.kubernetes.io/default-container"));
    if let Some(i) = default.and_then(|d| names.iter().position(|n| n == d)) {
        let d = names.remove(i);
        names.insert(0, d);
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pod(v: serde_json::Value) -> Pod {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn statuses() {
        let crash = pod(json!({
            "spec": {"containers": [{"name": "a"}]},
            "status": {"phase": "Running", "containerStatuses": [{
                "name": "a", "ready": false, "restartCount": 7, "image": "x", "imageID": "",
                "state": {"waiting": {"reason": "CrashLoopBackOff"}}
            }]}
        }));
        assert_eq!(status(&crash), "CrashLoopBackOff");
        assert_eq!(health(&status(&crash)), Health::Bad);
        assert_eq!(restarts(&crash), 7);

        let init = pod(json!({
            "spec": {"containers": [{"name": "a"}], "initContainers": [{"name": "i1"}, {"name": "i2"}]},
            "status": {"phase": "Pending", "initContainerStatuses": [
                {"name": "i1", "ready": true, "restartCount": 0, "image": "x", "imageID": "", "state": {"terminated": {"exitCode": 0}}},
                {"name": "i2", "ready": false, "restartCount": 0, "image": "x", "imageID": "", "state": {"running": {}}}
            ]}
        }));
        assert_eq!(status(&init), "Init:1/2");
        assert_eq!(health("Init:1/2"), Health::Pending);

        let oom = pod(json!({
            "spec": {"containers": [{"name": "a"}]},
            "status": {"phase": "Running", "containerStatuses": [{
                "name": "a", "ready": false, "restartCount": 1, "image": "x", "imageID": "",
                "state": {"terminated": {"exitCode": 137, "reason": "OOMKilled"}}
            }]}
        }));
        assert_eq!(status(&oom), "OOMKilled");

        let deleting = pod(
            json!({"metadata": {"deletionTimestamp": "2024-01-01T00:00:00Z"}, "status": {"phase": "Running"}}),
        );
        assert_eq!(status(&deleting), "Terminating");
    }

    #[test]
    fn default_container_first() {
        let p = pod(json!({
            "metadata": {"annotations": {"kubectl.kubernetes.io/default-container": "main"}},
            "spec": {"containers": [{"name": "sidecar"}, {"name": "main"}]}
        }));
        assert_eq!(containers(&p), vec!["main", "sidecar"]);
    }
}
