use crate::config::{Cluster, Node};
use crate::deps::SshManager;
use crate::node_client::{NodeClient, NodeClientError, NodeClientErrors, NodeClients};
use async_trait::async_trait;

#[allow(unused)]
pub struct MockSshManager {}

#[async_trait]
impl SshManager for MockSshManager {
    async fn node_connect(
        &self,
        _: &Cluster,
        _: &Node,
    ) -> Result<Box<dyn NodeClient>, NodeClientError> {
        todo!("implement me")
    }

    async fn cluster_connect(
        &self,
        _: &Cluster,
    ) -> (Option<NodeClients>, Option<NodeClientErrors>) {
        todo!("implement me")
    }
}

#[cfg(test)]
pub use mock_transport::*;

#[cfg(test)]
mod mock_transport {
    use crate::admin_session::ClusterAdmin;
    use crate::gateway_session::{ChannelEvent, ExecChannel, ExecTransport};
    use crate::namespaces::{self, Action, Mutation};
    use crate::node_client::{HostInfo, NodeClient, NodeClientError, SecretValues};
    use crate::object_list_item::ObjectListItem;
    use crate::skatelet::database::resource::ResourceType;
    use crate::skatelet::protocol::{self, Hello, Request, Response};
    use async_trait::async_trait;
    use std::collections::VecDeque;
    use std::error::Error;
    use std::sync::{Arc, Mutex};
    use tokio::sync::mpsc;

    pub fn namespace_record(namespace: &k8s_openapi::api::core::v1::Namespace) -> ObjectListItem {
        ObjectListItem {
            resource_type: ResourceType::Namespace,
            name: crate::util::NamespacedName::new(namespace.metadata.name.as_deref().unwrap(), ""),
            manifest_hash: namespaces::revision(namespace),
            manifest: Some(serde_yaml::to_value(namespace).unwrap()),
            generation: namespace.metadata.generation.unwrap_or(1),
            ..Default::default()
        }
    }

    /// Encodes responses as the gateway would write them.
    pub fn response_bytes(responses: &[Response]) -> Vec<u8> {
        let mut buf = vec![];
        for r in responses {
            protocol::write_frame(&mut buf, r).unwrap();
        }
        buf
    }

    /// One remote command a `MockTransport` was asked to run.
    #[derive(Debug, Clone, Default)]
    pub struct MockCall {
        pub command: String,
        pub stdin: Vec<u8>,
        pub stdin_closed: bool,
    }

    impl MockCall {
        /// Decodes stdin as a gateway session: a hello and exactly one request.
        pub fn frames(&self) -> (Hello, Request) {
            let mut r = &self.stdin[..];
            let hello = protocol::read_frame(&mut r).unwrap();
            let request = protocol::read_frame(&mut r).unwrap();
            assert!(r.is_empty(), "trailing bytes after the request");
            (hello, request)
        }
    }

    /// An `ExecTransport` that records each command and its stdin, and answers each
    /// opened channel with the next scripted list of events.
    #[derive(Clone, Default)]
    pub struct MockTransport {
        calls: Arc<Mutex<Vec<MockCall>>>,
        scripts: Arc<Mutex<VecDeque<Vec<ChannelEvent>>>>,
        /// Each channel waits this long before delivering an event.
        event_delay: Option<std::time::Duration>,
        stay_open: bool,
    }

    impl MockTransport {
        pub fn with_events(events: Vec<ChannelEvent>) -> Self {
            let t = MockTransport::default();
            t.push_events(events);
            t
        }

        /// One channel answering with these gateway frames and exit status 0.
        pub fn with_responses(responses: &[Response]) -> Self {
            Self::with_events(vec![
                ChannelEvent::Stdout(response_bytes(responses)),
                ChannelEvent::Exit(0),
            ])
        }

        /// Channels deliver each event after `delay`.
        pub fn with_event_delay(mut self, delay: std::time::Duration) -> Self {
            self.event_delay = Some(delay);
            self
        }

        pub fn staying_open(mut self) -> Self {
            self.stay_open = true;
            self
        }

        pub fn push_events(&self, events: Vec<ChannelEvent>) {
            self.scripts.lock().unwrap().push_back(events);
        }

        pub fn calls(&self) -> Vec<MockCall> {
            self.calls.lock().unwrap().clone()
        }
    }

    struct MockChannel {
        index: usize,
        calls: Arc<Mutex<Vec<MockCall>>>,
        events: VecDeque<ChannelEvent>,
        delay: Option<std::time::Duration>,
        stay_open: bool,
    }

    #[async_trait]
    impl ExecChannel for MockChannel {
        async fn write_stdin(&mut self, data: &[u8]) -> anyhow::Result<()> {
            let mut calls = self.calls.lock().unwrap();
            let call = &mut calls[self.index];
            anyhow::ensure!(!call.stdin_closed, "write after close");
            call.stdin.extend_from_slice(data);
            Ok(())
        }

        async fn close_stdin(&mut self) -> anyhow::Result<()> {
            self.calls.lock().unwrap()[self.index].stdin_closed = true;
            Ok(())
        }

        async fn next_event(&mut self) -> Option<ChannelEvent> {
            if let Some(d) = self.delay {
                tokio::time::sleep(d).await;
            }
            match self.events.pop_front() {
                None if self.stay_open && !self.calls.lock().unwrap()[self.index].stdin_closed => {
                    std::future::pending().await
                }
                event => event,
            }
        }
    }

    #[async_trait]
    impl ExecTransport for MockTransport {
        async fn open_exec(&self, command: &str) -> anyhow::Result<Box<dyn ExecChannel>> {
            let events = self
                .scripts
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| anyhow::anyhow!("no scripted channel for {:?}", command))?;
            let mut calls = self.calls.lock().unwrap();
            calls.push(MockCall {
                command: command.to_string(),
                ..Default::default()
            });
            Ok(Box::new(MockChannel {
                index: calls.len() - 1,
                calls: self.calls.clone(),
                events: events.into(),
                delay: self.event_delay,
                stay_open: self.stay_open,
            }))
        }
    }

    /// A `NodeClient` that records which operation was called and with what. With an
    /// admin transport, the admin operations also run the real admin path on it.
    #[derive(Clone, Default)]
    pub struct MockNodeClient {
        pub name: String,
        calls: Arc<Mutex<Vec<(String, String)>>>,
        admin_transport: Option<MockTransport>,
        /// `apply_resource` fails, as a node's admission check would, for manifests
        /// containing this text.
        reject_apply: Option<String>,
        /// `remove_resource_by_manifest` fails for manifests containing this text.
        reject_remove: Option<String>,
        lease_answers: Arc<Mutex<std::collections::VecDeque<Option<protocol::LeaseHolder>>>>,
        lease_error: Option<String>,
        lease_lost: bool,
        /// `get_node_system_info` fails with this error.
        system_info_error: Option<String>,
        /// `get_node_details` fails with this error, as an older gateway would.
        node_details_error: Option<String>,
        /// `logs` fails with this error.
        logs_error: Option<String>,
        /// `get_node_system_info` reports this, renamed to the node, instead of an empty
        /// host.
        host_info: Option<HostInfo>,
        namespaces: Arc<Mutex<Option<Vec<ObjectListItem>>>>,
        namespace_admin_error: Option<String>,
        reject_namespace: Option<String>,
        ignore_namespace_write: Option<String>,
        /// `namespace_inventory` over the deploy path fails with this error, as a node
        /// whose skatelet lacks the request would.
        namespace_inventory_error: Option<String>,
        /// Later `get_node_system_info` calls report these in turn, then the last one.
        later_host_infos: Arc<Mutex<(usize, Vec<HostInfo>)>>,
        /// `remove_resource` fails with this error.
        remove_error: Option<String>,
        /// `logs` sends these chunks before it returns.
        log_output: Vec<(crate::api::LogStream, String)>,
        endpoint: Option<crate::node_client::DeployEndpoint>,
        /// `volume_send` asks the answerer to sign this, then reports this many bytes,
        /// or fails with this error.
        volume_send: VolumeSendScript,
        /// Replies `volume_send` got to its sign request.
        pub sign_replies: Arc<Mutex<Vec<protocol::SignReply>>>,
        /// `apply_resource` takes this long and counts itself in flight, so tests can see
        /// whether applies to several nodes overlap.
        apply_overlap: Option<(std::time::Duration, ApplyOverlap)>,
        /// Applies and removes (admin ones too) take this long and are recorded in
        /// `CallTimes`, so tests can see how calls overlap and in what order they ran.
        call_times: Option<(std::time::Duration, CallTimes)>,
    }

    /// One timed call of a mock with `with_call_times`.
    #[derive(Clone, Debug)]
    pub struct TimedCall {
        pub node: String,
        pub op: String,
        pub manifest: String,
        pub start: std::time::Instant,
        pub end: std::time::Instant,
    }

    #[derive(Default)]
    struct CallTimesState {
        in_flight: usize,
        max: usize,
        /// node -> (in flight, max)
        per_node: std::collections::HashMap<String, (usize, usize)>,
        /// admin calls (in flight, max), across nodes
        admin: (usize, usize),
        calls: Vec<TimedCall>,
    }

    /// Timings of the calls of the mocks sharing it.
    #[derive(Clone, Default)]
    pub struct CallTimes {
        state: Arc<Mutex<CallTimesState>>,
    }

    impl CallTimes {
        /// Most calls in flight at once, across every node.
        pub fn max_in_flight(&self) -> usize {
            self.state.lock().unwrap().max
        }
        /// Most calls in flight at once on `node`.
        pub fn max_on_node(&self, node: &str) -> usize {
            self.state
                .lock()
                .unwrap()
                .per_node
                .get(node)
                .map(|(_, max)| *max)
                .unwrap_or_default()
        }
        /// Most admin calls in flight at once, across every node.
        pub fn max_admin(&self) -> usize {
            self.state.lock().unwrap().admin.1
        }
        /// Finished calls, in the order they finished.
        pub fn calls(&self) -> Vec<TimedCall> {
            self.state.lock().unwrap().calls.clone()
        }
    }

    /// How many `apply_resource` calls were in flight at once, across the mocks sharing it.
    #[derive(Clone, Default)]
    pub struct ApplyOverlap {
        state: Arc<Mutex<(usize, usize)>>, // (now, max)
    }

    impl ApplyOverlap {
        pub fn max_in_flight(&self) -> usize {
            self.state.lock().unwrap().1
        }
    }

    #[derive(Clone, Default)]
    pub struct VolumeSendScript {
        pub sign: Option<protocol::SignRequest>,
        pub bytes: u64,
        pub error: Option<String>,
        /// Reported for a `TransferProbe` request.
        pub probe: Option<protocol::ProbeResult>,
        /// Never finishes, after signing, like a send stalled on a dead link.
        pub hang: bool,
        /// Reported for a `check_only` `VolumeSend` as the volumes' measured size.
        pub size: Option<u64>,
    }

    impl MockNodeClient {
        pub fn new(name: &str) -> Self {
            MockNodeClient {
                name: name.to_string(),
                ..Default::default()
            }
        }

        /// `apply_resource` takes `delay` and is counted in `overlap`.
        pub fn with_apply_overlap(
            mut self,
            delay: std::time::Duration,
            overlap: ApplyOverlap,
        ) -> Self {
            self.apply_overlap = Some((delay, overlap));
            self
        }

        /// Applies and removes take `delay` and are recorded in `times`.
        pub fn with_call_times(mut self, delay: std::time::Duration, times: CallTimes) -> Self {
            self.call_times = Some((delay, times));
            self
        }

        /// With `with_call_times`, waits its delay, counted in flight, and records the call.
        async fn timed(&self, op: &str, manifest: &str) {
            let Some((delay, times)) = &self.call_times else {
                return;
            };
            let admin = op.ends_with("_admin");
            let start = std::time::Instant::now();
            {
                let mut st = times.state.lock().unwrap();
                st.in_flight += 1;
                st.max = st.max.max(st.in_flight);
                let node = st.per_node.entry(self.name.clone()).or_default();
                node.0 += 1;
                node.1 = node.1.max(node.0);
                if admin {
                    st.admin.0 += 1;
                    st.admin.1 = st.admin.1.max(st.admin.0);
                }
            }
            tokio::time::sleep(*delay).await;
            let mut st = times.state.lock().unwrap();
            st.in_flight -= 1;
            st.per_node.get_mut(&self.name).unwrap().0 -= 1;
            if admin {
                st.admin.0 -= 1;
            }
            st.calls.push(TimedCall {
                node: self.name.clone(),
                op: op.to_string(),
                manifest: manifest.to_string(),
                start,
                end: std::time::Instant::now(),
            });
        }

        pub fn with_admin_transport(mut self, t: MockTransport) -> Self {
            self.admin_transport = Some(t);
            self
        }

        /// Sends `chunks` from `logs`.
        pub fn with_log_output(mut self, chunks: &[(crate::api::LogStream, &str)]) -> Self {
            self.log_output = chunks.iter().map(|(s, t)| (*s, t.to_string())).collect();
            self
        }

        /// Fails `logs` with `error`.
        pub fn failing_logs(mut self, error: &str) -> Self {
            self.logs_error = Some(error.to_string());
            self
        }

        /// Fails `get_node_details` with `error`.
        pub fn failing_node_details(mut self, error: &str) -> Self {
            self.node_details_error = Some(error.to_string());
            self
        }

        /// Fails `get_node_system_info` with `error`.
        pub fn failing_system_info(mut self, error: &str) -> Self {
            self.system_info_error = Some(error.to_string());
            self
        }

        /// Reports `host_info`, renamed to this node, from `get_node_system_info`.
        pub fn with_host_info(mut self, host_info: HostInfo) -> Self {
            self.host_info = Some(host_info);
            self
        }

        pub fn with_namespaces(self, rows: Vec<ObjectListItem>) -> Self {
            *self.namespaces.lock().unwrap() = Some(rows);
            self
        }

        pub fn failing_namespace_admin(mut self, error: &str) -> Self {
            self.namespace_admin_error = Some(error.to_string());
            self
        }

        pub fn rejecting_namespace(mut self, name: &str) -> Self {
            self.reject_namespace = Some(name.to_string());
            self
        }

        pub fn ignoring_namespace_write(mut self, name: &str) -> Self {
            self.ignore_namespace_write = Some(name.to_string());
            self
        }

        pub fn failing_namespace_inventory(mut self, error: &str) -> Self {
            self.namespace_inventory_error = Some(error.to_string());
            self
        }

        /// With an admin transport, runs an admin Namespace command through the real
        /// sudo session, as the SSH client does.
        async fn namespace_sudo(
            &self,
            admin: Option<ClusterAdmin<'_>>,
            command: &str,
            payload: Option<&[u8]>,
        ) -> anyhow::Result<()> {
            if let (Some(admin), Some(t)) = (admin, &self.admin_transport) {
                let out = admin
                    .run_sudo(t, &self.name, command, payload, false)
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                anyhow::ensure!(out.exit_status == Some(0), "{}", out.stderr.trim());
            }
            Ok(())
        }

        fn initial_namespaces(&self) -> Vec<ObjectListItem> {
            self.host_info
                .as_ref()
                .and_then(|host| host.system_info.as_ref())
                .into_iter()
                .flat_map(|info| &info.resources)
                .filter(|row| row.resource_type == ResourceType::Namespace)
                .cloned()
                .collect()
        }

        /// Reports `host_info` from the next `get_node_system_info` call on.
        pub fn then_host_info(self, host_info: HostInfo) -> Self {
            self.later_host_infos.lock().unwrap().1.push(host_info);
            self
        }

        /// Fails `remove_resource` with `error`.
        pub fn failing_remove(mut self, error: &str) -> Self {
            self.remove_error = Some(error.to_string());
            self
        }

        /// Rejects `apply_resource` for manifests containing `needle`.
        pub fn rejecting_apply(mut self, needle: &str) -> Self {
            self.reject_apply = Some(needle.to_string());
            self
        }

        pub fn with_lease_busy(self, holder: protocol::LeaseHolder, times: usize) -> Self {
            self.lease_answers
                .lock()
                .unwrap()
                .extend(std::iter::repeat_n(Some(holder), times));
            self
        }

        pub fn with_lease_lost(mut self) -> Self {
            self.lease_lost = true;
            self
        }

        pub fn with_lease_error(mut self, error: &str) -> Self {
            self.lease_error = Some(error.to_string());
            self
        }

        /// Fails `remove_resource_by_manifest` for manifests containing `needle`.
        pub fn rejecting_remove(mut self, needle: &str) -> Self {
            self.reject_remove = Some(needle.to_string());
            self
        }

        pub fn with_deploy_endpoint(mut self, e: crate::node_client::DeployEndpoint) -> Self {
            self.endpoint = Some(e);
            self
        }

        pub fn with_volume_send(mut self, script: VolumeSendScript) -> Self {
            self.volume_send = script;
            self
        }

        /// `(operation, argument)` pairs, in call order.
        pub fn calls(&self) -> Vec<(String, String)> {
            self.calls.lock().unwrap().clone()
        }

        fn record(&self, op: &str, arg: &str) {
            self.calls
                .lock()
                .unwrap()
                .push((op.to_string(), arg.to_string()));
        }
    }

    #[async_trait]
    impl NodeClient for MockNodeClient {
        async fn namespace_inventory(
            &self,
            admin: Option<ClusterAdmin<'_>>,
        ) -> anyhow::Result<Vec<ObjectListItem>> {
            self.record(
                "namespace_inventory",
                if admin.is_some() { "admin" } else { "deploy" },
            );
            if admin.is_some()
                && let Some(error) = &self.namespace_admin_error
            {
                anyhow::bail!("{error}");
            }
            if admin.is_none()
                && let Some(error) = &self.namespace_inventory_error
            {
                anyhow::bail!("{error}");
            }
            self.namespace_sudo(admin, "skatelet admin namespace-inventory-v1", None)
                .await?;
            let mut rows = self.namespaces.lock().unwrap();
            let mut result = rows
                .get_or_insert_with(|| self.initial_namespaces())
                .clone();
            if admin.is_none() {
                for row in &mut result {
                    if namespaces::protected(row)
                        && let Some(document) = &mut row.manifest
                    {
                        document["metadata"]["annotations"]["skate.io/protected"] =
                            true.to_string().into();
                        document["metadata"]["annotations"]
                            .as_mapping_mut()
                            .unwrap()
                            .remove(namespaces::GRANTS);
                    }
                }
            }
            Ok(result)
        }

        async fn mutate_namespace(
            &self,
            admin: Option<ClusterAdmin<'_>>,
            request: &Mutation,
        ) -> anyhow::Result<()> {
            let mode = if admin.is_some() { "admin" } else { "deploy" };
            self.record("mutate_namespace", &format!("{mode} {}", request.name));
            self.namespace_sudo(
                admin,
                "skatelet admin mutate-namespace-v1",
                Some(&serde_json::to_vec(request)?),
            )
            .await?;
            anyhow::ensure!(
                self.reject_namespace.as_deref() != Some(&request.name),
                "namespace write rejected"
            );
            let mut rows = self.namespaces.lock().unwrap();
            let rows = rows.get_or_insert_with(|| self.initial_namespaces());
            let found = rows.iter().position(|row| row.name.name == request.name);
            let expected = found.map(|i| (rows[i].generation, rows[i].manifest_hash.clone()));
            anyhow::ensure!(expected == request.expected, "namespace copy changed");
            if self.ignore_namespace_write.as_deref() == Some(&request.name) {
                return Ok(());
            }
            match &request.action {
                Action::Apply(namespace) => {
                    let row = namespace_record(namespace);
                    if let Some(i) = found {
                        rows[i] = row;
                    } else {
                        rows.push(row);
                    }
                }
                Action::MarkDeleting => {
                    let i = found.ok_or_else(|| anyhow::anyhow!("namespace missing"))?;
                    rows[i].manifest.as_mut().unwrap()["metadata"]["annotations"]["skate.io/deleting"] =
                        true.to_string().into();
                }
                Action::Finalize => {
                    if let Some(i) = found {
                        rows.remove(i);
                    }
                }
            }
            Ok(())
        }

        async fn cordon(&self, cordon: bool) -> Result<(), Box<dyn Error>> {
            self.record("cordon", if cordon { "true" } else { "false" });
            Ok(())
        }
        async fn create_job(
            &self,
            namespace: &str,
            from: &str,
            name: &str,
            wait: bool,
        ) -> Result<(), Box<dyn Error>> {
            self.record(
                "create_job",
                &format!("{} {} {} {}", namespace, from, name, wait),
            );
            Ok(())
        }
        async fn logs(
            &self,
            request: &crate::api::LogRequest,
            tx: crate::api::LogSender,
        ) -> Result<(), Box<dyn Error>> {
            let r = request;
            self.record(
                "logs",
                &format!(
                    "{} {} {} {} {}",
                    r.kind, r.name, r.namespace, r.follow, r.tail
                ),
            );
            for (stream, text) in &self.log_output {
                let _ = tx.send(crate::api::LogChunk {
                    node: self.name.clone(),
                    stream: *stream,
                    text: text.clone(),
                });
            }
            match &self.logs_error {
                Some(e) => Err(anyhow::anyhow!("{e}").into()),
                None => Ok(()),
            }
        }
        async fn get_node_system_info(
            &self,
            secret_values: SecretValues<'_>,
        ) -> Result<HostInfo, Box<dyn Error>> {
            self.record("get_node_system_info", &format!("{:?}", secret_values));
            if let (SecretValues::Include(admin), Some(t)) = (secret_values, &self.admin_transport)
            {
                crate::admin_session::admin_system_info_with_secrets(admin, t, &self.name).await?;
            }
            if let Some(e) = &self.system_info_error {
                return Err(anyhow::anyhow!("{e}").into());
            }
            let host_info = {
                let mut later = self.later_host_infos.lock().unwrap();
                later.0 += 1;
                match later.0 {
                    1 => self.host_info.clone(),
                    n => later
                        .1
                        .get(n - 2)
                        .or(later.1.last())
                        .cloned()
                        .or(self.host_info.clone()),
                }
            };
            Ok(match &host_info {
                Some(h) => HostInfo {
                    node_name: self.name.clone(),
                    ..h.clone()
                },
                None => HostInfo {
                    node_name: self.name.clone(),
                    ..Default::default()
                },
            })
        }
        async fn get_node_details(
            &self,
        ) -> Result<crate::skatelet::system::NodeDetails, Box<dyn Error>> {
            self.record("get_node_details", "");
            match &self.node_details_error {
                Some(e) => Err(anyhow::anyhow!("{e}").into()),
                None => Ok(crate::skatelet::system::NodeDetails {
                    uptime_secs: 3600,
                    kernel_version: Some("6.8.0".to_string()),
                    ..Default::default()
                }),
            }
        }
        async fn get_node_bootstrap_info(&self) -> Result<HostInfo, Box<dyn Error>> {
            self.record("get_node_bootstrap_info", "");
            Ok(HostInfo::default())
        }
        async fn admin_provision(
            &self,
            admin: ClusterAdmin<'_>,
            binary: Option<&[u8]>,
            spec_json: &[u8],
        ) -> Result<(), Box<dyn Error>> {
            self.record("admin_provision", &String::from_utf8_lossy(spec_json));
            if let Some(t) = &self.admin_transport {
                crate::admin_session::admin_provision(admin, t, &self.name, binary, spec_json)
                    .await?;
            }
            Ok(())
        }
        async fn apply_resource(&self, manifest: &str) -> Result<(String, String), Box<dyn Error>> {
            self.record("apply_resource", manifest);
            self.timed("apply_resource", manifest).await;
            if let Some((delay, overlap)) = &self.apply_overlap {
                {
                    let mut st = overlap.state.lock().unwrap();
                    st.0 += 1;
                    st.1 = st.1.max(st.0);
                }
                tokio::time::sleep(*delay).await;
                overlap.state.lock().unwrap().0 -= 1;
            }
            if let Some(needle) = &self.reject_apply
                && manifest.contains(needle.as_str())
            {
                return Err(format!(
                    "admission denied for {} (policy: /etc/skate/policy.yaml)",
                    needle
                )
                .into());
            }
            Ok(Default::default())
        }
        async fn apply_resource_expecting(
            &self,
            manifest: &str,
            expect: protocol::Expected,
        ) -> Result<(String, String), Box<dyn Error>> {
            self.record("expect", &format!("{:?}", expect));
            self.apply_resource(manifest).await
        }
        async fn take_write_lease(
            &self,
            command: &str,
        ) -> Result<crate::gateway_session::LeaseOutcome, Box<dyn Error>> {
            self.record("take_write_lease", command);
            if let Some(e) = &self.lease_error {
                return Err(anyhow::anyhow!("{e}").into());
            }
            Ok(
                match self.lease_answers.lock().unwrap().pop_front().flatten() {
                    Some(holder) => crate::gateway_session::LeaseOutcome::Busy(Some(holder)),
                    None if self.lease_lost => crate::gateway_session::LeaseOutcome::Held(
                        crate::gateway_session::HeldLease::lost(),
                    ),
                    None => crate::gateway_session::LeaseOutcome::Held(
                        crate::gateway_session::HeldLease::none(),
                    ),
                },
            )
        }
        async fn apply_resource_admin(
            &self,
            admin: ClusterAdmin<'_>,
            manifest: &str,
        ) -> Result<(String, String), Box<dyn Error>> {
            self.record("apply_resource_admin", manifest);
            self.timed("apply_resource_admin", manifest).await;
            match &self.admin_transport {
                Some(t) => crate::admin_session::admin_apply(admin, t, &self.name, manifest).await,
                None => Ok(Default::default()),
            }
        }
        async fn remove_resource(
            &self,
            resource_type: ResourceType,
            name: &str,
            namespace: &str,
            tombstone: Option<i64>,
        ) -> Result<(String, String), Box<dyn Error>> {
            let tombstone = tombstone
                .map(|t| format!(" tombstone={t}"))
                .unwrap_or_default();
            self.record(
                "remove_resource",
                &format!("{} {} {}{}", resource_type, name, namespace, tombstone),
            );
            match &self.remove_error {
                Some(e) => Err(anyhow::anyhow!("{e}").into()),
                None => Ok((format!("removed {name}\n"), String::new())),
            }
        }
        async fn forget_tombstones(
            &self,
            objects: &[crate::skatelet::protocol::ObjectRef],
        ) -> Result<(), Box<dyn Error>> {
            let objects = objects
                .iter()
                .map(|o| format!("{} {} {}", o.kind, o.name, o.namespace))
                .collect::<Vec<_>>()
                .join(",");
            self.record("forget_tombstones", &objects);
            Ok(())
        }
        async fn remove_resource_by_manifest(
            &self,
            manifest: &str,
        ) -> Result<(String, String), Box<dyn Error>> {
            self.record("remove_resource_by_manifest", manifest);
            self.timed("remove_resource_by_manifest", manifest).await;
            if let Some(needle) = &self.reject_remove
                && manifest.contains(needle.as_str())
            {
                return Err(format!("failed to remove {}", needle).into());
            }
            Ok(Default::default())
        }
        async fn remove_resource_by_manifest_admin(
            &self,
            admin: ClusterAdmin<'_>,
            manifest: &str,
        ) -> Result<(String, String), Box<dyn Error>> {
            self.record("remove_resource_by_manifest_admin", manifest);
            self.timed("remove_resource_by_manifest_admin", manifest)
                .await;
            match &self.admin_transport {
                Some(t) => {
                    crate::admin_session::admin_remove_by_manifest(admin, t, &self.name, manifest)
                        .await
                }
                None => Ok(Default::default()),
            }
        }
        async fn exec_pty_channel(
            &self,
            cmd: &str,
            term: &str,
            size: crate::gateway_session::PtySize,
        ) -> Result<Box<dyn ExecChannel>, Box<dyn Error>> {
            self.record(
                "exec_pty_channel",
                &format!("{term} {}x{} {cmd}", size.cols, size.rows),
            );
            match &self.admin_transport {
                Some(t) => Ok(t.open_exec(cmd).await?),
                None => Err("no transport for exec_pty_channel".into()),
            }
        }
        async fn exec_channel(&self, cmd: &str) -> Result<Box<dyn ExecChannel>, Box<dyn Error>> {
            self.record("exec_channel", cmd);
            match &self.admin_transport {
                Some(t) => Ok(t.open_exec(cmd).await?),
                None => Err("no transport for exec_channel".into()),
            }
        }
        async fn execute_to_sender(
            &self,
            cmd: &str,
            _: mpsc::Sender<String>,
        ) -> Result<(), Box<dyn Error>> {
            self.record("execute_to_sender", cmd);
            Ok(())
        }
        async fn execute(&self, cmd: &str, _: bool) -> Result<String, Box<dyn Error>> {
            self.record("execute", cmd);
            Ok(String::new())
        }
        fn node_name(&self) -> String {
            self.name.clone()
        }
        fn deploy_endpoint(&self) -> Option<crate::node_client::DeployEndpoint> {
            self.endpoint.clone()
        }
        async fn volume_send(
            &self,
            request: Request,
            answer: &mut dyn crate::gateway_session::SignAnswer,
        ) -> Result<crate::gateway_session::Collected, Box<dyn Error>> {
            self.record("volume_send", &serde_json::to_string(&request).unwrap());
            let script = self.volume_send.clone();
            if let Some(req) = script.sign {
                let reply = answer.answer(req).await;
                self.sign_replies.lock().unwrap().push(reply);
            }
            if script.hang {
                std::future::pending::<()>().await;
            }
            if let Some(e) = script.error {
                return Err(e.into());
            }
            if let Some(probe) = script.probe {
                return Ok(crate::gateway_session::Collected {
                    events: vec![serde_json::json!({ protocol::TRANSFER_PROBE_EVENT: probe })],
                    ..Default::default()
                });
            }
            if let Request::VolumeSend {
                check_only: true, ..
            } = request
            {
                return Ok(crate::gateway_session::Collected {
                    events: script
                        .size
                        .map(|s| serde_json::json!({ protocol::VOLUME_SIZE_EVENT: s }))
                        .into_iter()
                        .collect(),
                    ..Default::default()
                });
            }
            Ok(crate::gateway_session::Collected {
                events: vec![serde_json::json!({ protocol::VOLUME_SENT_EVENT: script.bytes })],
                ..Default::default()
            })
        }
        async fn connect(_: &crate::config::Node) -> Result<Self, NodeClientError> {
            unimplemented!("MockNodeClient is constructed directly")
        }
    }
}
