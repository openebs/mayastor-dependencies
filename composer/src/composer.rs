use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::Mutex,
    thread,
    time::Duration,
};

use bollard::{
    container::{
        Config, CreateContainerOptions, ListContainersOptions, LogsOptions, NetworkingConfig,
        RemoveContainerOptions, RestartContainerOptions, StopContainerOptions,
    },
    errors::Error,
    network::{CreateNetworkOptions, ListNetworksOptions},
    service::{
        ContainerSummary, EndpointIpamConfig, EndpointSettings, HostConfig, Ipam, Mount,
        MountTypeEnum, Network, PortMap,
    },
    Docker,
};
use futures::{StreamExt, TryStreamExt};
use ipnetwork::Ipv4Network;
use once_cell::sync::OnceCell;
use strum_macros::{Display, EnumString};

use bollard::{
    auth::DockerCredentials,
    container::KillContainerOptions,
    exec::{CreateExecOptions, StartExecResults},
    image::CreateImageOptions,
    models::{ContainerCreateResponse, ContainerInspectResponse, IpamConfig},
    network::{ConnectNetworkOptions, DisconnectNetworkOptions},
};
use futures::future::{join_all, try_join_all};

/// Converts a vector of Strings into vector of OsStrings.
fn into_os_strs(v: &[String]) -> Vec<OsString> {
    v.iter().map(OsString::from).collect()
}

pub const TEST_NET_NAME: &str = "engine-testing-network";
pub const TEST_LABEL_PREFIX: &str = "io.composer.test";
pub const TEST_NET_NETWORK: &str = "10.1.0.0/16";

/// Serializes the network setup, as clusters which share it may be created at the same time.
static NETWORK_SETUP: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Clone, EnumString, Display, Debug, PartialEq)]
pub enum NetworkMode {
    #[strum(serialize = "host")]
    Host,
    #[strum(serialize = "bridge")]
    Bridge,
}
/// Additional configuration.
#[derive(Default, Debug)]
struct AdditionalConfig {
    /// Secondary target directory.
    target_dir: Option<OsString>,
    /// Additional binds.
    binds: Vec<(String, String)>,
    /// Additional components of PATH env var.
    paths: Vec<String>,
}

static PROJECT_ROOT: OnceCell<PathBuf> = OnceCell::new();
static ADDITIONAL_CONFIG: OnceCell<Mutex<AdditionalConfig>> = OnceCell::new();

/// Initialize the composer with target project root.
/// Must be called before any Binary object is constructed.
/// If initialised more than once, the `project_root` **MUST** match previous initialisations.
pub fn initialize<T: AsRef<Path>>(project_root: T) {
    let project_root = project_root.as_ref().to_path_buf();
    let bin_prefix = project_root.clone();
    match PROJECT_ROOT.get() {
        Some(root) => {
            assert!(
                root.eq(&project_root),
                "Attempting to re-initialise composer with a different project root directory"
            );
        }
        None => {
            tracing::trace!(
                "Project directory set to {}",
                project_root.to_str().unwrap()
            );
            PROJECT_ROOT.get_or_init(|| project_root);
        }
    }

    let mut cfg = ADDITIONAL_CONFIG
        .get_or_init(|| Mutex::new(AdditionalConfig::default()))
        .lock()
        .unwrap();

    if std::env::var("ASAN_ENABLE").unwrap_or_default() == "1" {
        // When AddressSanitized (ASAN) is enabled, the binary is put in a different target dir like
        // this:
        // "target/x86_64-unknown-linux-gnu/<debug|release|...>/deps/<bin>".
        // If the binary has this form, use the second portion as an additional target path.
        if let Ok(t) = executable_path().strip_prefix(bin_prefix) {
            let parts: Vec<_> = t.components().map(|s| s.as_os_str()).collect();

            if parts.len() == 5 && parts[0] == "target" && parts[3] == "deps" {
                cfg.target_dir = Some(OsString::from(parts[1]));
            }
        }

        // We also have to have `llvm-symbolizer` utility in PATH in order to decode correctly
        // symbols in ASAN output.
        if let Ok(path) = std::env::var("LLVM_SYMBOLIZER_DIR") {
            let path = path.as_str().to_owned();
            cfg.binds.push((path.clone(), path.clone()));
            cfg.paths.push(path);
        }
    }
}

/// Returns path of the test's binary.
fn executable_path() -> PathBuf {
    PathBuf::from(std::env::args_os().next().unwrap())
}

/// Path to local binary and arguments
#[derive(Default, Debug, Clone)]
pub struct Binary {
    path: PathBuf,
    arguments: Vec<String>,
    nats_arg: Option<String>,
    env: HashMap<String, String>,
    binds: HashMap<String, String>,
    privileged: Option<bool>,
}

impl Binary {
    /// Setup local binary from target debug and arguments
    pub fn from_dbg(name: &str) -> Self {
        Self::from_build_type("debug", name)
    }
    /// Setup local binary from target for the given build type.
    pub fn from_build_type(build_type: &str, name: &str) -> Self {
        let cfg = ADDITIONAL_CONFIG.get().unwrap().lock().unwrap();

        let project_root = PROJECT_ROOT.get().expect("Project root is not initialized");
        let mut path = project_root.clone();
        path.push("target");

        if let Some(tgt_dir) = &cfg.target_dir {
            path.push(tgt_dir);
        }

        path.push(build_type);
        path.push(name);

        let mut res = Self::new(&path, vec![]);

        cfg.binds.iter().for_each(|(k, v)| {
            res.binds.insert(k.clone(), v.clone());
        });

        let paths = cfg.paths.join(":");
        res.with_env("PATH", &paths)
    }
    /// Setup binary from path
    pub fn from_path<T: AsRef<Path>>(name: T) -> Self {
        Self::new(name, vec![])
    }
    /// Add single argument
    /// Only one argument can be passed per use. So instead of:
    ///
    /// # Self::from_dbg("hello")
    /// .with_arg("-n nats")
    /// # ;
    ///
    /// usage would be:
    ///
    /// # Self::from_dbg("hello")
    /// .with_arg("-n")
    /// .with_arg("nats")
    /// # ;
    pub fn with_arg(mut self, arg: &str) -> Self {
        self.arguments.push(arg.into());
        self
    }
    /// Add multiple arguments via a vector
    pub fn with_args<S: Into<String>>(mut self, mut args: Vec<S>) -> Self {
        self.arguments.extend(args.drain(..).map(|s| s.into()));
        self
    }
    /// Set the nats endpoint via the provided argument
    pub fn with_nats(mut self, arg: &str) -> Self {
        self.nats_arg = Some(arg.to_string());
        self
    }
    /// Add environment variables for the container
    pub fn with_env(mut self, key: &str, val: &str) -> Self {
        if let Some(old) = self.env.insert(key.into(), val.into()) {
            println!("Replaced key {key} val {old} with val {val}");
        }
        self
    }
    /// use a volume binds between host path and container container
    pub fn with_bind(mut self, host: &str, container: &str) -> Self {
        self.binds.insert(container.to_string(), host.to_string());
        self
    }
    /// use a volume binds between the same host path and container container
    pub fn with_direct_bind(self, path: &str) -> Self {
        self.with_bind(path, path)
    }
    /// run the container as privileged
    pub fn with_privileged(mut self, enable: Option<bool>) -> Self {
        self.privileged = enable;
        self
    }
    /// pick up the nats argument name for a particular binary from nats_arg
    /// and fill up the nats server endpoint using the network name
    fn setup_nats(&mut self, network: &str) {
        if let Some(nats_arg) = self.nats_arg.take() {
            if !nats_arg.is_empty() {
                self.arguments.push(nats_arg);
                self.arguments.push(format!("nats.{network}:4222"));
            }
        }
    }

    fn command(&self) -> OsString {
        self.path.clone().into_os_string()
    }

    fn commands(&self) -> Vec<OsString> {
        let mut v = vec![self.command()];
        v.extend(into_os_strs(&self.arguments));
        v
    }

    /// Run the `which` command to get location of the named binary
    pub fn which<T: AsRef<Path>>(name: T) -> std::io::Result<String> {
        let output = std::process::Command::new("which")
            .arg(name.as_ref())
            .output()?;
        if !output.status.success() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                name.as_ref().to_str().unwrap(),
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().into())
    }

    fn new<T: AsRef<Path>>(path: T, args: Vec<String>) -> Self {
        Self {
            path: PathBuf::from(Self::which(path).expect("Binary path should exist!")),
            arguments: args,
            ..Default::default()
        }
    }
}

const RUST_LOG_DEFAULT: &str =
    "debug,actix_web=debug,actix=debug,h2=info,hyper=info,tower_buffer=info,tower=info,bollard=info,rustls=info,reqwest=info,composer=info";

/// Policy for when to pull images when creating the container.
#[derive(Default, Clone, Debug)]
pub enum ImagePullPolicy {
    /// Only pull if the image is not cached locally.
    #[default]
    IfNotPresent,
    /// Always pull when starting a container, if the locally cached image is not up to date.
    Always,
}

impl std::str::FromStr for ImagePullPolicy {
    type Err = String;
    fn from_str(source: &str) -> Result<Self, Self::Err> {
        match source.to_ascii_lowercase().as_str() {
            "ifnotpresent" => Ok(Self::IfNotPresent),
            "always" => Ok(Self::Always),
            _ => Err(format!("Could not parse the ImagePullPolicy: {source}")),
        }
    }
}

/// Specs of the allowed containers include only the binary path
/// (relative to src) and the required arguments
#[derive(Default, Clone, Debug)]
pub struct ContainerSpec {
    /// Name of the container
    name: ContainerName,
    /// Base image of the container
    image: Option<String>,
    /// Image pull policy
    image_pull_policy: ImagePullPolicy,
    /// Command to run
    command: Option<OsString>,
    /// Entrypoint
    entrypoint: Option<Vec<String>>,
    /// command arguments to run
    arguments: Option<Vec<String>>,
    /// local binary
    binary: Option<Binary>,
    /// Port mapping to host ports
    port_map: Option<PortMap>,
    /// Bypass the container image's port mapping
    bypass_image_port_map: bool,
    /// Network alias names
    network_aliases: Option<Vec<String>>,
    /// Use Init container
    init: Option<bool>,
    /// Key-Map of environment variables
    /// Starts with RUST_LOG=debug,h2=info
    env: HashMap<String, String>,
    /// Volume bind dst/source
    binds: HashMap<String, String>,
    /// Run the container as privileged
    privileged: Option<bool>,
    /// Use default container mounts (like /tmp and /var/tmp)
    bypass_default_mounts: bool,
    /// Bind binary directory instead of binary itself.
    bind_binary_dir: bool,
}

impl ContainerSpec {
    /// Create new ContainerSpec from name and binary
    pub fn from_binary(name: &str, binary: Binary) -> Self {
        Self {
            name: name.into(),
            env: binary.env.clone(),
            binary: Some(binary),
            init: Some(true),
            ..Default::default()
        }
    }
    /// Create new ContainerSpec from name and image
    pub fn from_image(name: &str, image: &str) -> Self {
        Self {
            name: name.into(),
            init: Some(true),
            image: Some(image.into()),
            ..Default::default()
        }
    }
    /// Set the image pull policy
    pub fn with_pull_policy(mut self, policy: ImagePullPolicy) -> Self {
        self.image_pull_policy = policy;
        self
    }
    /// Add port mapping from container to host
    pub fn with_portmap(mut self, from: &str, to: &str) -> Self {
        let from = if from.contains('/') {
            from.to_string()
        } else {
            format!("{from}/tcp")
        };
        let binding = bollard::service::PortBinding {
            host_ip: None,
            host_port: Some(to.into()),
        };
        if let Some(pm) = &mut self.port_map {
            pm.insert(from, Some(vec![binding]));
        } else {
            let mut port_map = bollard::service::PortMap::new();
            port_map.insert(from, Some(vec![binding]));
            self.port_map = Some(port_map);
        }
        self
    }
    /// Bypass the container image's port map
    pub fn with_bypass_port_map(mut self, bypass: bool) -> Self {
        self.bypass_image_port_map = bypass;
        self
    }
    /// Add an alias to the container
    pub fn with_alias(mut self, alias: &str) -> Self {
        match self.network_aliases.as_mut() {
            None => self.network_aliases = Some(vec![alias.into()]),
            Some(aliases) => {
                aliases.push(alias.into());
            }
        };
        self
    }
    /// use or not predefined mounts for the container.
    pub fn with_bypass_default_mounts(mut self, bypass: bool) -> Self {
        self.bypass_default_mounts = bypass;
        self
    }
    /// Add environment key-val, eg for setting the RUST_LOG
    /// If a key already exists, the value is replaced
    pub fn with_env(mut self, key: &str, val: &str) -> Self {
        if let Some(old) = self.env.insert(key.into(), val.into()) {
            if old.is_empty() {
                tracing::trace!("Set key {key}");
            } else {
                tracing::trace!("Replaced key {key} val \"{old}\" with val \"{val}\"");
            }
        }
        self
    }
    /// Add single argument
    /// Only one argument can be passed per use. So instead of:
    ///
    /// # Self::from_image("hello", "hello")
    /// .with_arg("-n nats")
    /// # ;
    ///
    /// usage would be:
    ///
    /// # Self::from_image("hello", "hello")
    /// .with_arg("-n")
    /// .with_arg("nats")
    /// # ;
    pub fn with_arg(mut self, arg: &str) -> Self {
        match self.arguments.as_mut() {
            None => self.arguments = Some(vec![arg.into()]),
            Some(args) => {
                args.push(arg.into());
            }
        };
        self
    }
    /// Add multiple arguments via a vector
    pub fn with_args<S: Into<String>>(mut self, args: Vec<S>) -> Self {
        match self.arguments.as_mut() {
            None => self.arguments = Some(args.into_iter().map(Into::into).collect()),
            Some(arguments) => {
                arguments.extend(args.into_iter().map(Into::into));
            }
        };
        self
    }
    /// Use a specific command to execute
    /// Note: this is not the entrypoint!
    pub fn with_cmd(mut self, command: &OsStr) -> Self {
        self.command = Some(OsString::from(command));
        self
    }
    /// Add a container entrypoint
    pub fn with_entrypoint<S: Into<String>>(mut self, entrypoint: S) -> Self {
        self.entrypoint = Some(vec![entrypoint.into()]);
        self
    }
    /// Add a container entrypoint with arguments
    pub fn with_entrypoints<S: Into<String>>(mut self, entrypoints: Vec<S>) -> Self {
        self.entrypoint = Some(entrypoints.into_iter().map(Into::into).collect());
        self
    }
    /// Use a volume binds between host path and container container
    pub fn with_bind(mut self, host: &str, container: &str) -> Self {
        self.binds.insert(container.to_string(), host.to_string());
        self
    }
    /// Use a volume binds between the same host path and container container
    pub fn with_direct_bind(self, path: &str) -> Self {
        self.with_bind(path, path)
    }
    /// List of volume binds with each element as host:container
    fn binds(&self) -> Vec<String> {
        let mut vec = vec![];
        self.binds.iter().for_each(|(container, host)| {
            vec.push(format!("{host}:{container}"));
        });
        if let Some(binary) = &self.binary {
            binary.binds.iter().for_each(|(container, host)| {
                vec.push(format!("{host}:{container}"));
            });
        }
        vec.dedup();
        vec
    }
    /// Run the container as privileged
    pub fn with_privileged(mut self, enable: Option<bool>) -> Self {
        self.privileged = enable;
        self
    }
    /// Check if the container is to run as privileged
    pub fn privileged(&self) -> Option<bool> {
        if self.privileged.is_some() {
            self.privileged
        } else if let Some(binary) = &self.binary {
            binary.privileged
        } else {
            None
        }
    }
    /// If host binary is used, enable binding of host binary directory
    /// instead of the path of the binary itself.
    ///
    /// The allows to access files in binary directory within the container.
    /// For example, this is needed when the binary is linked to
    /// a shared library located in the same directory.
    ///
    /// This option is false by default.
    pub fn with_bind_binary_dir(mut self, enable: bool) -> Self {
        self.bind_binary_dir = enable;
        self
    }

    /// Environment variables as a vector with each element as:
    /// "{key}={value}"
    fn environment(&self) -> Vec<String> {
        let mut vec = vec![];
        self.env.iter().for_each(|(k, v)| {
            vec.push(format!("{k}={v}"));
        });
        vec
    }
    /// Command/entrypoint followed by/and arguments
    fn commands(&self, network: &str) -> Vec<OsString> {
        let mut commands = vec![];
        if let Some(mut binary) = self.binary.clone() {
            binary.setup_nats(network);
            commands.extend(binary.commands());
        } else if let Some(command) = self.command.clone() {
            commands.push(command);
        }
        let args = self.arguments.clone().unwrap_or_default();
        commands.extend(into_os_strs(&args));
        commands
    }
    /// Container spec's entrypoint
    fn entrypoint(&self, default_image: &Option<String>) -> Vec<String> {
        if let Some(entrypoint) = &self.entrypoint {
            entrypoint.clone()
        } else if self.binary.is_some() && default_image.is_some() && self.init.unwrap_or(true) {
            vec!["/sbin/tini".to_string(), "--".to_string()]
        } else {
            vec![]
        }
    }
    /// Get the container command, if any
    fn command(&self, network: &str) -> Option<OsString> {
        if let Some(mut binary) = self.binary.clone() {
            binary.setup_nats(network);
            Some(binary.command())
        } else {
            self.command.clone()
        }
    }
}

#[derive(Clone)]
pub struct Builder {
    /// name of the experiment this name will be used as a network and labels
    /// this way we can "group" all objects within docker to match this test
    /// test. It is highly recommend you use a sane name for this as it will
    /// help you during debugging
    name: String,
    /// containers we want to create, note these are our containers only
    containers: Vec<(ContainerSpec, Ipv4Addr)>,
    /// existing containers and their (IDs, Ipv4)
    existing_containers: HashMap<ContainerName, (ContainerId, Ipv4Addr)>,
    /// container shutdown order
    shutdown_order: Vec<ContainerName>,
    /// the network used by this experiment
    network: Ipv4Network,
    /// network mode for the test.
    /// XXX: Currently only use this to set 'host' mode if needed. Untested with
    /// other modes.
    network_mode: Option<NetworkMode>,
    /// reuse existing containers
    reuse: bool,
    /// prefix for labels set on containers and networks
    ///   $prefix.name = $name will be created automatically
    label_prefix: String,
    /// allow cleaning up on a panic (if clean is true)
    allow_clean_on_panic: bool,
    /// delete the container and network when dropped
    clean: bool,
    /// destroy existing containers on the same network, if any
    prune: bool,
    /// prune matching existing containers
    /// useful when we want to recreate matching containers, and leave everything else alone
    prune_matching: bool,
    /// run all containers on build
    autorun: bool,
    /// base image for image-less containers
    image: Option<String>,
    /// output container logs on panic
    logs_on_panic: bool,
    /// Add custom RUST_LOG env.
    rust_log: Option<String>,
    /// Add custom RUST_LOG_SILENCE env.
    rust_log_silence: Option<String>,
    /// the network shared with others, otherwise we've our own, named after us
    shared_network: Option<String>,
    /// prefix for the names of the containers in docker
    container_prefix: String,
    /// publish the container ports on the host
    publish_ports: bool,
    /// the part of the network where the container ips are assigned from
    ip_range: Option<Ipv4Network>,
}

impl Default for Builder {
    fn default() -> Self {
        Builder::new()
    }
}

/// trait to allow extensibility using the Builder pattern
pub trait BuilderConfigure {
    fn configure(&self, cfg: Builder) -> Result<Builder, Box<dyn std::error::Error>>;
}

impl Builder {
    /// construct a new builder for `[ComposeTest']
    pub fn new() -> Self {
        Self {
            name: TEST_NET_NAME.to_string(),
            containers: Default::default(),
            existing_containers: Default::default(),
            shutdown_order: vec![],
            network: TEST_NET_NETWORK.parse().expect("Valid network config"),
            network_mode: None,
            reuse: false,
            label_prefix: TEST_LABEL_PREFIX.to_string(),
            allow_clean_on_panic: true,
            clean: true,
            prune: true,
            prune_matching: false,
            autorun: true,
            image: None,
            logs_on_panic: true,
            rust_log: None,
            rust_log_silence: None,
            shared_network: None,
            container_prefix: String::new(),
            publish_ports: true,
            ip_range: None,
        }
    }

    /// get the name of the experiment
    pub fn get_name(&self) -> String {
        self.name.clone()
    }

    /// load information existing containers by querying the docker network
    pub async fn load_existing_containers(mut self) -> Self {
        tracing::trace!("Loading Existing containers");
        let composer = self.clone().build_only().await.unwrap();
        let containers = composer
            .list_network_containers(self.network_name())
            .await
            .unwrap();
        for container in containers {
            let networks = container
                .network_settings
                .unwrap_or_default()
                .networks
                .unwrap_or_default();
            if let Some(n) = container.names.unwrap_or_default().first() {
                if let Some(endpoint) = networks.get(self.network_name()) {
                    if let Some(ip) = endpoint.ip_address.clone() {
                        if let Ok(ip) = ip.parse() {
                            tracing::debug!("Reloading existing container: {}", n);
                            let name = &n[1..];
                            let name = name.strip_prefix(&self.container_prefix).unwrap_or(name);
                            self.existing_containers
                                .insert(name.into(), (container.id.unwrap_or_default(), ip));
                        }
                    }
                }
            }
        }
        tracing::trace!("Loaded Existing containers");
        self
    }

    /// configure the `Builder` using the `BuilderConfigure` trait
    pub fn configure(
        self,
        cfg: impl BuilderConfigure,
    ) -> Result<Builder, Box<dyn std::error::Error>> {
        cfg.configure(self)
    }

    /// finds the next unused ip
    pub fn next_ip(&self) -> Result<Ipv4Addr, Error> {
        for ip in 2..=255u32 {
            if let Some(ip) = self.ip_range.unwrap_or(self.network).nth(ip) {
                if self.existing_containers.values().all(|(_, e)| e != &ip)
                    && self.containers.iter().all(|(_, e)| e != &ip)
                {
                    return Ok(ip);
                }
            }
        }
        Err(bollard::errors::Error::IOError {
            err: std::io::Error::new(std::io::ErrorKind::AddrNotAvailable, "No available ip"),
        })
    }

    /// next ordinal container ip for the given container name
    /// (useful in case we're recreating an existing container and "inheriting" its ip)
    pub fn next_ip_for_name(&self, name: &str) -> Result<Ipv4Addr, Error> {
        if let Some(container) = self.existing_containers.get(name) {
            Ok(container.1)
        } else {
            self.next_ip()
        }
    }

    /// run all containers on build
    pub fn autorun(mut self, run: bool) -> Builder {
        self.autorun = run;
        self
    }

    /// set the network for this test
    pub fn network(mut self, network: &str) -> Result<Builder, Error> {
        self.network = Self::parse_network(network)?;
        Ok(self)
    }

    fn parse_network(network: &str) -> Result<Ipv4Network, Error> {
        network
            .parse()
            .map_err(|error| bollard::errors::Error::IOError {
                err: std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("Invalid network format: {error}"),
                ),
            })
    }

    /// the name of the network used by the containers
    fn network_name(&self) -> &str {
        self.shared_network.as_ref().unwrap_or(&self.name)
    }

    /// set the network mode for this test.
    pub fn network_mode(mut self, mode: NetworkMode) -> Builder {
        self.network_mode = Some(mode);
        self
    }

    /// the name to be used as labels and network name
    pub fn name(mut self, name: &str) -> Builder {
        self.name = name.to_string();
        self
    }

    /// set different label prefix for the network label
    pub fn label_prefix(mut self, prefix: &str) -> Builder {
        self.label_prefix = prefix.to_string();
        self
    }

    /// Use a network which is shared with others, rather than our own, so they can run at the
    /// same time. It's created when missing, but it's not removed with us.
    /// Each must have a different name, container prefix and `ip_range` from the network, and
    /// at most one of them may publish its ports.
    pub fn with_shared_network(mut self, name: &str, ip_range: &str) -> Result<Builder, Error> {
        self.shared_network = Some(name.to_string());
        self.ip_range = Some(Self::parse_network(ip_range)?);
        Ok(self)
    }

    /// Prefix the names of the containers in docker, where they must be unique.
    /// This is also how the containers reach each other, but this library
    /// still refers to them by the name they were added with.
    pub fn with_container_prefix(mut self, prefix: &str) -> Builder {
        self.container_prefix = prefix.to_string();
        self
    }

    /// Whether to publish the container ports on the host, which is the default.
    /// Otherwise the containers can only be reached through their own address.
    pub fn with_publish_ports(mut self, publish: bool) -> Builder {
        self.publish_ports = publish;
        self
    }

    /// Get the ip of a container which has been added.
    pub fn container_ip(&self, name: &str) -> Option<Ipv4Addr> {
        self.containers
            .iter()
            .find(|(c, _)| c.name == name)
            .map(|(_, ip)| *ip)
    }

    /// add an io-engine container with a name
    pub fn add_container(self, name: &str) -> Builder {
        self.add_container_spec(ContainerSpec::from_binary(
            name,
            Binary::from_path("io-engine"),
        ))
    }

    /// add a debug io-engine container with a name
    pub fn add_container_dbg(self, name: &str) -> Builder {
        self.add_container_spec(ContainerSpec::from_binary(
            name,
            Binary::from_dbg("io-engine"),
        ))
    }

    /// check if a container exists
    pub fn container_exists(&self, name: &str) -> bool {
        self.containers.iter().any(|(c, _)| c.name == name)
            || self.existing_containers.contains_key(name)
    }

    /// add a generic container which runs a local binary
    pub fn add_container_spec(mut self, spec: ContainerSpec) -> Builder {
        if let Some(container) = self.existing_containers.get(&spec.name) {
            tracing::debug!("Reusing container: {}", spec.name);
            let next_ip = container.1;
            self.existing_containers.remove(&spec.name);
            self.containers.push((spec, next_ip));
        } else {
            let next_ip = if self.network_mode == Some(NetworkMode::Host) {
                Ipv4Addr::new(127, 0, 0, 1)
            } else {
                self.next_ip().unwrap()
            };
            tracing::debug!("Adding container: {}, ip: {}", spec.name, next_ip);
            self.containers.push((spec, next_ip));
        }
        self
    }

    /// add a generic container which runs a local binary
    pub fn add_container_bin(self, name: &str, bin: Binary) -> Builder {
        self.add_container_spec(ContainerSpec::from_binary(name, bin))
    }

    /// add a docker container which will be pulled if not present
    pub fn add_container_image(self, name: &str, image: Binary) -> Builder {
        self.add_container_spec(ContainerSpec::from_binary(name, image))
    }

    /// attempt to reuse and restart containers instead of starting new ones
    pub fn with_reuse(mut self, reuse: bool) -> Builder {
        self.reuse = reuse;
        self.prune = !reuse;
        self
    }

    /// set all the prune and reuse flags
    pub fn with_prune_reuse(mut self, prune: bool, prune_matching: bool, reuse: bool) -> Builder {
        self.reuse = reuse;
        self.prune = prune;
        self.prune_matching = prune_matching;
        self
    }

    /// clean on drop?
    pub fn with_clean(mut self, enable: bool) -> Builder {
        self.clean = enable;
        self
    }

    /// allow clean on panic if clean is set
    pub fn with_clean_on_panic(mut self, enable: bool) -> Builder {
        self.allow_clean_on_panic = enable;
        self
    }

    /// prune containers and networks on start
    pub fn with_prune(mut self, enable: bool) -> Builder {
        self.prune = enable;
        self.prune_matching = enable;
        self
    }

    /// If set, add RUST_LOG to all containers where it's not already set.
    pub fn with_rust_log(mut self, rust_log: impl Into<Option<String>>) -> Builder {
        self.rust_log = rust_log.into();
        self
    }
    /// If set, add RUST_LOG_SILENCE to all containers where it's not already set.
    pub fn with_rust_log_silence(mut self, rust_log_silence: impl Into<Option<String>>) -> Builder {
        self.rust_log_silence = rust_log_silence.into();
        self
    }

    /// output logs on panic
    pub fn with_logs(mut self, enable: bool) -> Builder {
        self.logs_on_panic = enable;
        self
    }

    /// Output logs on drop if there was a panic.
    pub fn logs_on_panic(&self) -> bool {
        self.logs_on_panic
    }
    /// Cleans containers on drop.
    pub fn clean(&self) -> bool {
        self.clean
    }
    /// Cleans containers on drop if there was a panic.
    pub fn clean_on_panic(&self) -> bool {
        self.allow_clean_on_panic
    }
    /// Prune containers on start.
    pub fn prune(&self) -> bool {
        self.prune
    }

    /// use base image for all binary containers
    pub fn with_base_image<S: Into<Option<String>>>(mut self, image: S) -> Builder {
        self.image = image.into();
        self
    }

    /// with the following shutdown order
    pub fn with_shutdown_order(mut self, shutdown: Vec<String>) -> Builder {
        self.shutdown_order = shutdown;
        self
    }

    /// build the config and start the containers
    pub async fn build(self) -> Result<ComposeTest, Box<dyn std::error::Error>> {
        let autorun = self.autorun;
        let mut compose = self.build_only().await?;
        if autorun {
            compose.start_all().await?;
        }
        Ok(compose)
    }

    /// Modify/Map existing container spec's.
    /// Handy to bulk-modify all containers.
    pub fn with_spec_map(mut self, mut fnn: impl FnMut(ContainerSpec) -> ContainerSpec) -> Builder {
        self.containers = self
            .containers
            .into_iter()
            .map(|(s, i)| (fnn(s), i))
            .collect::<Vec<_>>();
        self
    }

    fn override_flags(flag: &mut bool, flag_name: &str) {
        let key = format!("COMPOSE_{}", flag_name.to_ascii_uppercase());
        if let Some(val) = std::env::var_os(&key) {
            let clean = match val.to_str().unwrap_or_default() {
                "true" => true,
                "false" => false,
                _ => return,
            };
            if clean != *flag {
                tracing::warn!(
                    "env::{} => Overriding the {} flag to {}",
                    key,
                    flag_name,
                    clean
                );
                *flag = clean;
            }
        }
    }
    /// override clean flags with environment variable
    /// useful for testing without having to change the code
    fn override_debug_flags(&mut self) {
        Self::override_flags(&mut self.clean, "clean");
        Self::override_flags(&mut self.allow_clean_on_panic, "allow_clean_on_panic");
        Self::override_flags(&mut self.logs_on_panic, "logs_on_panic");
        let mut use_alpine = false;
        Self::override_flags(&mut use_alpine, "alpine");
        if use_alpine {
            self.image = Some("alpine:latest".to_string());
        }
    }

    /// build the config but don't start the containers
    async fn build_only(mut self) -> Result<ComposeTest, Box<dyn std::error::Error>> {
        self.override_debug_flags();

        let srcdir = PROJECT_ROOT
            .get()
            .expect("Project root is not initialized")
            .clone();
        let docker = Docker::connect_with_unix_defaults()?;

        let ipam_config = IpamConfig {
            subnet: Some(format!(
                "{}/{}",
                self.network.network(),
                self.network.prefix()
            )),
            ip_range: None,
            gateway: Some(self.network.nth(1).unwrap().to_string()),
            auxiliary_addresses: None,
        };
        let ipam = Ipam {
            driver: Some("default".into()),
            config: Some(vec![ipam_config]),
            options: None,
        };

        let mut compose = ComposeTest {
            name: self.name.clone(),
            srcdir,
            docker,
            network_id: "".to_string(),
            network_mode: self.network_mode.clone(),
            containers: Default::default(),
            shutdown_order: self.shutdown_order,
            ipam: if self.network_mode == Some(NetworkMode::Host) {
                None
            } else {
                Some(ipam)
            },
            label_prefix: self.label_prefix,
            reuse: self.reuse,
            allow_clean_on_panic: self.allow_clean_on_panic,
            clean: self.clean,
            prune: self.prune,
            prune_matching: self.prune_matching,
            image: self.image,
            logs_on_panic: self.logs_on_panic,
            rust_log: self.rust_log,
            rust_log_silence: self.rust_log_silence,
            shared_network: self.shared_network,
            container_prefix: self.container_prefix,
            publish_ports: self.publish_ports,
        };

        if self.network_mode == Some(NetworkMode::Host) {
            let host_nw = &compose.host_network().await?[0];
            compose.network_id = host_nw.id.clone().unwrap();
        } else {
            compose.network_id = compose.network_create().await.map_err(|e| e.to_string())?;
        }

        let compose_ref = &compose;
        let create_threads = self
            .containers
            .iter()
            .map(|(spec, ip)| async move {
                let response = compose_ref.create_container(spec, *ip).await;
                response.map(|r| (r, spec, *ip))
            })
            .collect::<Vec<_>>();

        tracing::trace!("Creating all containers");
        let result = try_join_all(create_threads).await?;
        tracing::trace!("Created all containers");

        for (response, spec, ip) in result {
            compose
                .containers
                .insert(spec.name.to_string(), (response.id, ip));
        }

        Ok(compose)
    }
}

///
/// Some types to avoid confusion when
///
/// different networks are referred to, internally as networkId in docker
type NetworkId = String;
/// container name
type ContainerName = String;
/// container ID
type ContainerId = String;

#[derive(Clone, Debug)]
pub struct ComposeTest {
    /// used as the network name
    name: String,
    /// the source dir the tests are run in
    srcdir: PathBuf,
    /// handle to the docker daemon
    docker: Docker,
    /// the network id is used to attach containers to networks
    network_id: NetworkId,
    /// network mode for the test.
    /// XXX: Currently only use this to set 'host' mode if needed. Untested with
    /// other modes.
    network_mode: Option<NetworkMode>,
    /// the name of containers and their (IDs, Ipv4) we have created
    /// perhaps not an ideal data structure, but we can improve it later
    /// if we need to
    containers: HashMap<ContainerName, (ContainerId, Ipv4Addr)>,
    /// container shutdown order
    shutdown_order: Vec<ContainerName>,
    /// the default network configuration we use for our test cases
    ipam: Option<Ipam>,
    /// prefix for labels set on containers and networks
    ///   $prefix.name = $name will be created automatically
    label_prefix: String,
    /// reuse existing containers
    reuse: bool,
    /// allow cleaning up on a panic (if clean is set)
    allow_clean_on_panic: bool,
    /// automatically clean up the things we have created for this test
    clean: bool,
    /// remove existing containers on the same network
    prune: bool,
    /// remove matching existing containers
    prune_matching: bool,
    /// base image for image-less containers
    image: Option<String>,
    /// output container logs on panic
    logs_on_panic: bool,
    /// Add custom RUST_LOG env.
    rust_log: Option<String>,
    /// Add custom RUST_LOG_SILENCE env.
    rust_log_silence: Option<String>,
    /// the network shared with others, otherwise we've our own, named after us
    shared_network: Option<String>,
    /// prefix for the names of the containers in docker
    container_prefix: String,
    /// publish the container ports on the host
    publish_ports: bool,
}

impl Drop for ComposeTest {
    /// destroy the containers and network. Notice that we use sync code here
    fn drop(&mut self) {
        if thread::panicking() && self.logs_on_panic {
            self.print_all_logs();
        }

        if self.clean && (!thread::panicking() || self.allow_clean_on_panic) {
            self.shutdown_order.iter().for_each(|c| {
                let c = self.docker_ref(c);
                std::process::Command::new("docker")
                    .args(["kill", "-s", "term", c])
                    .output()
                    .unwrap();
            });

            self.containers.keys().for_each(|c| {
                let c = self.docker_ref(c);
                std::process::Command::new("docker")
                    .args(["kill", "-s", "term", c])
                    .output()
                    .unwrap();
                std::process::Command::new("docker")
                    .args(["kill", c])
                    .output()
                    .unwrap();
                std::process::Command::new("docker")
                    .args(["rm", "-v", c])
                    .output()
                    .unwrap();
            });

            if self.shared_network.is_none() {
                std::process::Command::new("docker")
                    .args(["network", "rm", &self.name])
                    .output()
                    .unwrap();
            }
        }
    }
}

impl ComposeTest {
    /// Create a new network, with default settings. If a network with the same
    /// name already exists it will be reused. Note that we do not check the
    /// networking IP and/or subnets
    async fn network_create(&mut self) -> Result<NetworkId, Error> {
        let _setup = NETWORK_SETUP.lock().await;
        let network_name = self.network_name().to_string();
        let mut net = self.network_list_labeled().await?;
        if !net.is_empty() {
            let first = net.pop().unwrap();
            if Some(&network_name) == first.name.as_ref() {
                // reuse the same network
                self.network_id = first.id.unwrap();
                // but clean up the existing containers
                self.prune_network_containers(&network_name, self.prune)
                    .await?;
                return Ok(self.network_id.clone());
            } else {
                self.network_remove_labeled().await?;
            }
        }

        let name_label = self.label_prefix();
        // we use the same network everywhere
        let create_opts = CreateNetworkOptions {
            name: network_name.as_str(),
            check_duplicate: true,
            driver: "bridge",
            internal: false,
            attachable: true,
            ingress: false,
            ipam: self.ipam.clone().unwrap_or_default(),
            enable_ipv6: false,
            options: vec![("com.docker.network.bridge.name", "mayabridge0")]
                .into_iter()
                .collect(),
            labels: vec![(name_label.as_str(), network_name.as_str())]
                .into_iter()
                .collect(),
        };

        self.docker.create_network(create_opts).await.map(|r| {
            self.network_id = r.id.unwrap();
            self.network_id.clone()
        })
    }

    async fn network_remove_labeled(&self) -> Result<(), Error> {
        self.network_prune_labeled(true).await
    }
    async fn network_prune_labeled(&self, prune: bool) -> Result<(), Error> {
        let our_networks = self.network_list_labeled().await?;
        for network in our_networks {
            let name = &network.name.unwrap();
            self.prune_network_containers(name, prune).await?;
            if prune {
                self.network_remove(name).await?;
            }
        }
        Ok(())
    }

    /// The name of the network used by the containers.
    pub fn network_name(&self) -> &str {
        self.shared_network.as_ref().unwrap_or(&self.name)
    }

    /// Whether the network is shared with others, so it should not be removed with us.
    pub fn is_network_shared(&self) -> bool {
        self.shared_network.is_some()
    }

    /// The name of a container in docker.
    fn docker_name(&self, name: &str) -> String {
        format!("{}{name}", self.container_prefix)
    }

    /// What docker knows a container by: its id if it's one of ours, otherwise it's taken
    /// as is, as it may be the name or the id of any other container.
    fn docker_ref<'a>(&'a self, name: &'a str) -> &'a str {
        match self.containers.get(name) {
            Some((id, _)) => id.as_str(),
            None => name,
        }
    }

    /// remove all containers from the network
    pub async fn remove_network_containers(&self, network: &str) -> Result<(), Error> {
        self.prune_network_containers(network, true).await
    }
    /// remove all containers from the network
    pub async fn prune_network_containers(&self, network: &str, prune: bool) -> Result<(), Error> {
        let containers = self.list_network_containers(network).await?;
        let mut prune_containers = Vec::with_capacity(containers.len());
        for k in &containers {
            let name = k.id.clone().unwrap();
            tracing::trace!("Lookup container for removal: {:?}", k.names);
            if prune || (self.prune_matching && self.containers.contains_key(&name)) {
                prune_containers.push(async move {
                    let remove = self.remove_container(&name).await;
                    if remove.is_ok() {
                        while let Ok(_c) = self.docker.inspect_container(&name, None).await {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                    remove
                });
            }
        }
        try_join_all(prune_containers).await?;
        tracing::trace!("Pruned all containers");
        Ok(())
    }

    async fn network_remove(&self, name: &str) -> Result<(), Error> {
        tracing::debug!("Removing network: {}", name);
        // if the network is not found, its not an error, any other error is
        // reported as such. Networks can only be destroyed when all containers
        // attached to it are removed. To get a list of attached
        // containers, use network_list()
        if let Err(error) = self.docker.remove_network(name).await {
            if !matches!(
                error,
                Error::DockerResponseServerError {
                    status_code: 404,
                    ..
                }
            ) {
                return Err(error);
            }
        }

        Ok(())
    }

    /// list all the docker networks with our filter
    pub async fn network_list_labeled(&self) -> Result<Vec<Network>, Error> {
        self.docker
            .list_networks(Some(ListNetworksOptions {
                filters: vec![("label", vec![self.label_prefix().as_str()])]
                    .into_iter()
                    .collect(),
            }))
            .await
    }

    /// get host network.
    pub async fn host_network(&self) -> Result<Vec<Network>, Error> {
        self.docker
            .list_networks(Some(ListNetworksOptions {
                filters: vec![("driver", vec!["host"])].into_iter().collect(),
            }))
            .await
    }

    /// List the containers in the network or, when it's the shared one, only our own.
    async fn list_network_containers(&self, name: &str) -> Result<Vec<ContainerSummary>, Error> {
        if self.shared_network.as_deref() == Some(name) {
            return self.list_cluster_containers().await;
        }
        self.docker
            .list_containers(Some(ListContainersOptions {
                all: true,
                filters: vec![("network", vec![name])].into_iter().collect(),
                ..Default::default()
            }))
            .await
    }

    /// list containers
    pub async fn list_cluster_containers(&self) -> Result<Vec<ContainerSummary>, Error> {
        self.docker
            .list_containers(Some(ListContainersOptions {
                all: true,
                filters: vec![(
                    "label",
                    vec![format!("{}.name={}", self.label_prefix, self.name).as_str()],
                )]
                .into_iter()
                .collect(),
                ..Default::default()
            }))
            .await
    }

    /// Get a map of the loaded containers
    pub fn containers(&self) -> &HashMap<ContainerName, (ContainerId, Ipv4Addr)> {
        &self.containers
    }

    /// get the container with the provided name
    pub async fn get_cluster_container(
        &self,
        name: &str,
    ) -> Result<Option<ContainerSummary>, Error> {
        let (id, _) = self.containers.get(name).unwrap();
        let all = self
            .docker
            .list_containers(Some(ListContainersOptions {
                all: true,
                filters: vec![(
                    "label",
                    vec![format!("{}.name={}", self.label_prefix, self.name).as_str()],
                )]
                .into_iter()
                .collect(),
                ..Default::default()
            }))
            .await?;
        Ok(all.iter().find(|c| c.id.as_ref() == Some(id)).cloned())
    }

    /// remove a container from the configuration
    async fn remove_container(&self, name: &str) -> Result<(), Error> {
        tracing::debug!("Removing container: {}", name);
        self.docker
            .remove_container(
                name,
                Some(RemoveContainerOptions {
                    v: true,
                    force: true,
                    link: false,
                }),
            )
            .await?;

        Ok(())
    }

    /// remove all containers and its network
    async fn remove_all(&self) -> Result<(), Error> {
        for k in &self.containers {
            let id = self.docker_ref(k.0);
            self.stop(k.0).await?;
            self.remove_container(id).await?;
            while let Ok(_c) = self.docker.inspect_container(id, None).await {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
        if self.shared_network.is_none() {
            self.network_remove(&self.name).await?;
        }
        Ok(())
    }

    fn spec_environment(&self, spec: &ContainerSpec) -> Vec<String> {
        let mut env = spec.environment();

        if !spec.env.contains_key("RUST_LOG") {
            let rust_log = if let Some(rust_log) = &self.rust_log {
                rust_log.as_str()
            } else {
                RUST_LOG_DEFAULT
            };
            env.push(format!("RUST_LOG={rust_log}"));
        }

        if let Some(rust_log_silence) = &self.rust_log_silence {
            if !spec.env.contains_key("RUST_LOG_SILENCE") {
                env.push(format!("RUST_LOG_SILENCE={rust_log_silence}"));
            }
        }

        env
    }

    /// we need to construct several objects to create a setup that meets our
    /// liking:
    ///
    /// (1) hostconfig: that configures the host side of the container, i.e what
    /// features/settings from the host perspective do we want too setup
    /// for the container. (2) endpoints: this allows us to plugin in the
    /// container into our network configuration (3) config: the actual
    /// config which includes the above objects
    async fn create_container(
        &self,
        spec: &ContainerSpec,
        ipv4: Ipv4Addr,
    ) -> Result<ContainerCreateResponse, Error> {
        let docker_name = self.docker_name(&spec.name);
        tracing::debug!("Creating container: {docker_name}");

        if self.prune || self.prune_matching {
            tracing::debug!("Killing/Removing container: {docker_name}");
            let _ = self
                .docker
                .remove_container(
                    &docker_name,
                    Some(RemoveContainerOptions {
                        v: false,
                        force: true,
                        link: false,
                    }),
                )
                .await;
        }

        self.pull_image_if_required(spec).await;

        let srcdir_str = self.srcdir.to_str().unwrap();
        let mut binds = vec![
            format!("{srcdir_str}:{srcdir_str}"),
            "/dev/hugepages:/dev/hugepages:rw".into(),
        ];

        binds.extend(spec.binds());
        if let Some(bin) = &spec.binary {
            binds.push("/nix:/nix:ro".into());
            if !bin.path.starts_with("/nix") || !bin.path.starts_with(&self.srcdir) {
                let path: &Path = if spec.bind_binary_dir {
                    bin.path.parent().unwrap()
                } else {
                    bin.path.as_path()
                };
                let path = path.to_str().unwrap();
                binds.push(format!("{path}:{path}"));
            }
            if (spec.image.is_some() || self.image.is_some()) && spec.init.unwrap_or(true) {
                if let Ok(tini) = Binary::which("tini") {
                    binds.push(format!("{}:{}", tini, "/sbin/tini"));
                }
            }
        }

        let mounts = if !spec.bypass_default_mounts {
            vec![
                // DPDK needs to have a /tmp
                Mount {
                    target: Some("/tmp".into()),
                    typ: Some(MountTypeEnum::TMPFS),
                    ..Default::default()
                },
                // mayastor needs to have a /var/tmp
                Mount {
                    target: Some("/var/tmp".into()),
                    typ: Some(MountTypeEnum::TMPFS),
                    ..Default::default()
                },
            ]
        } else {
            vec![]
        };

        let mut host_config = HostConfig {
            binds: Some(binds),
            mounts: Some(mounts),
            cap_add: Some(vec![
                "SYS_ADMIN".to_string(),
                "IPC_LOCK".into(),
                "SYS_NICE".into(),
                "SYS_RESOURCE".into(),
            ]),
            privileged: spec.privileged(),
            security_opt: Some(vec!["seccomp=unconfined".into()]),
            init: spec.init,
            port_bindings: spec.port_map.clone(),
            network_mode: self.network_mode.as_ref().map(|n| n.to_string()),
            ..Default::default()
        };

        let mut endpoints_config = HashMap::new();
        endpoints_config.insert(
            self.network_name(),
            EndpointSettings {
                network_id: Some(self.network_id.to_string()),
                ipam_config: Some(EndpointIpamConfig {
                    ipv4_address: if self.network_mode == Some(NetworkMode::Host) {
                        None
                    } else {
                        Some(ipv4.to_string())
                    },
                    ..Default::default()
                }),
                aliases: spec.network_aliases.clone(),
                ..Default::default()
            },
        );

        let mut env = self.spec_environment(spec);
        env.push(format!("MY_POD_IP={ipv4}"));

        // figure out which ports to expose based on the port mapping
        let mut exposed_ports = HashMap::new();
        if let Some(map) = spec.port_map.as_ref() {
            map.iter().for_each(|binding| {
                exposed_ports.insert(binding.0.as_str(), HashMap::new());
            })
        }

        let mut cmd = spec.commands(&self.name);
        let image = spec
            .image
            .as_ref()
            .map_or_else(|| self.image.as_deref(), |s| Some(s.as_str()));

        let mut entrypoint = into_os_strs(&spec.entrypoint(&self.image));

        if let Some(image) = image {
            // merge our host config with the container image's default host config parameters
            let image = self.docker.inspect_image(image).await.unwrap();
            let config = image.config.unwrap_or_default();
            let mut img_cmd = into_os_strs(&config.cmd.unwrap_or_default());
            if !img_cmd.is_empty() && spec.command(&self.network_id).is_none() {
                // keep the default commands first, this way we can use the spec's cmd
                // as additional arguments
                img_cmd.extend(cmd);
                cmd = img_cmd;
            }
            let mut img_entrypoint = into_os_strs(&config.entrypoint.unwrap_or_default());
            if !img_entrypoint.is_empty() && entrypoint.is_empty() {
                // use the entrypoint from the container image
                entrypoint = img_entrypoint;
            } else if !entrypoint.is_empty() && spec.command(&self.network_id).is_none() {
                // extend the container image entrypoint with the command
                img_entrypoint.extend(cmd);
                // the new command now is the entrypoint plus the commands
                cmd = img_entrypoint;
            }
            host_config.init = None;
            match host_config.port_bindings.as_mut() {
                _ if !spec.bypass_image_port_map => {}
                None => {
                    let mut port_map = bollard::service::PortMap::new();
                    for (port, _) in config.exposed_ports.unwrap_or_default() {
                        port_map.insert(
                            port.clone(),
                            Some(vec![bollard::service::PortBinding {
                                host_ip: None,
                                host_port: port.split('/').next().map(ToString::to_string),
                            }]),
                        );
                    }
                    if !port_map.is_empty() {
                        host_config.port_bindings = Some(port_map);
                    }
                }
                Some(port_map) => {
                    for (port, _) in config.exposed_ports.unwrap_or_default() {
                        port_map.insert(
                            port.clone(),
                            Some(vec![bollard::service::PortBinding {
                                host_ip: None,
                                host_port: port.split('/').next().map(ToString::to_string),
                            }]),
                        );
                    }
                }
            }
        }

        if !self.publish_ports {
            host_config.port_bindings = None;
        }

        let name_label = format!("{}.name", self.label_prefix);
        let config = Config {
            cmd: Some(cmd.iter().map(|s| s.to_str().unwrap()).collect()),
            env: Some(env.iter().map(|s| s.as_str()).collect()),
            entrypoint: Some(entrypoint.iter().map(|s| s.to_str().unwrap()).collect()),
            image,
            hostname: Some(docker_name.as_str()),
            host_config: Some(host_config),
            networking_config: Some(NetworkingConfig { endpoints_config }),
            working_dir: Some(self.srcdir.to_str().unwrap()),
            // Don't declare anonymous volumes here: the paths are bind mounted when needed, and
            // for image based containers an anonymous /nix volume makes docker copy the image's
            // whole nix store into a new volume on every create (~1s).
            labels: Some(
                vec![(name_label.as_str(), self.name.as_str())]
                    .into_iter()
                    .collect(),
            ),
            exposed_ports: Some(exposed_ports),
            ..Default::default()
        };

        let container = self
            .docker
            .create_container(
                Some(CreateContainerOptions {
                    name: docker_name.as_str(),
                    platform: None,
                }),
                config,
            )
            .await?;

        Ok(container)
    }

    /// Pulls the docker image, if one is specified and is not present locally
    async fn pull_missing_image(&self, image: &str) {
        let image = if !image.contains(':') {
            format!("{image}:latest")
        } else {
            image.to_string()
        };
        if !self.image_exists(&image).await {
            self.pull_image(&image).await;
        }
    }

    /// Pulls the docker image, if one is specified and is not present locally
    async fn pull_image_if_required(&self, spec: &ContainerSpec) {
        if let Some(image) = &spec.image {
            match spec.image_pull_policy {
                ImagePullPolicy::IfNotPresent => {
                    self.pull_missing_image(image).await;
                }
                ImagePullPolicy::Always => {
                    self.pull_image(image).await;
                }
            }
        }
    }

    /// Check if image exists locally
    async fn image_exists(&self, image: &str) -> bool {
        let images = self.docker.list_images::<String>(None).await.unwrap();
        images
            .iter()
            .any(|i| i.repo_tags.iter().any(|t| t == image))
    }

    /// Pulls the docker image
    async fn pull_image(&self, image: &str) {
        let credentials = match (std::env::var("DOCKER_USER"), std::env::var("DOCKER_PASS")) {
            (Ok(username), Ok(password)) => Some(DockerCredentials {
                username: Some(username),
                password: Some(password),
                ..Default::default()
            }),
            _ => None,
        };

        let mut stream = self
            .docker
            .create_image(
                Some(CreateImageOptions {
                    from_image: image,
                    ..Default::default()
                }),
                None,
                credentials,
            )
            .into_future()
            .await;

        let mut last = std::time::Instant::now();
        while let Some(result) = stream.0.as_ref() {
            let info = result.as_ref().unwrap();
            if last.elapsed() > std::time::Duration::from_secs(5) {
                tracing::info!("Pulling {}: {:?}", image, &info);
                last = std::time::Instant::now();
            }
            stream = stream.1.into_future().await;
        }
    }

    /// start the container
    pub async fn start(&self, name: &str) -> Result<(), Error> {
        tracing::trace!("Start container: {}", name);
        let id = self
            .containers
            .get(name)
            .ok_or(bollard::errors::Error::IOError {
                err: std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("Can't start container {name} as it was not configured"),
                ),
            })?;
        if !self.reuse || self.prune_matching {
            tracing::debug!("Starting container: {}, ip: {}", name, id.1);
            self.docker
                .start_container::<&str>(id.0.as_str(), None)
                .await?;
        }

        Ok(())
    }

    /// stop the container
    pub async fn stop(&self, name: &str) -> Result<(), Error> {
        let id = self.containers.get(name).unwrap();
        self.stop_id(id.0.as_str()).await
    }

    /// stop the container by its id
    pub async fn stop_id(&self, id: &str) -> Result<(), Error> {
        self.docker
            .stop_container(id, Some(StopContainerOptions { t: 3 }))
            .await
    }

    /// kill the container
    pub async fn kill(&self, name: &str) -> Result<(), Error> {
        let id = self.containers.get(name).unwrap();
        self.kill_id(id.0.as_str()).await
    }

    /// kill the container by its id
    pub async fn kill_id(&self, id: &str) -> Result<(), Error> {
        self.docker
            .kill_container(id, Some(KillContainerOptions { signal: "SIGKILL" }))
            .await
    }

    /// restart the container
    pub async fn restart(&self, name: &str) -> Result<(), Error> {
        let (id, _) = self.containers.get(name).unwrap();
        self.restart_id(id.as_str()).await
    }

    /// restart the container id
    pub async fn restart_id(&self, id: &str) -> Result<(), Error> {
        self.docker
            .restart_container(id, Some(RestartContainerOptions { t: 3 }))
            .await
    }

    /// disconnect container from the network
    pub async fn disconnect(&self, container_name: &str) -> Result<(), Error> {
        let id = self.containers.get(container_name).unwrap();
        self.docker
            .disconnect_network(
                &self.network_id,
                DisconnectNetworkOptions {
                    container: id.0.as_str(),
                    force: false,
                },
            )
            .await
    }

    /// reconnect container to the network, with its original ip address
    pub async fn reconnect(&self, container_name: &str) -> Result<(), Error> {
        let (id, ip) = self.containers.get(container_name).unwrap();
        self.docker
            .connect_network(
                &self.network_id,
                ConnectNetworkOptions {
                    container: id.as_str(),
                    endpoint_config: EndpointSettings {
                        ipam_config: Some(EndpointIpamConfig {
                            ipv4_address: Some(ip.to_string()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                },
            )
            .await
    }

    /// get the logs from the container. It would be nice to make it implicit
    /// that is, when you make a rpc call, whatever logs where created due to
    /// that are returned
    pub async fn logs(&self, name: &str) -> Result<(), Error> {
        let logs = self
            .docker
            .logs(
                self.docker_ref(name),
                Some(LogsOptions {
                    follow: false,
                    stdout: true,
                    stderr: true,
                    since: 0, // TODO log lines since last call?
                    until: 0,
                    timestamps: false,
                    tail: "all",
                }),
            )
            .try_collect::<Vec<_>>()
            .await?;

        logs.iter().for_each(|l| print!("{name}:{l}"));
        Ok(())
    }

    /// get the logs from all of the containers. It would be nice to make it
    /// implicit that is, when you make a rpc call, whatever logs where
    /// created due to that are returned
    pub async fn logs_all(&self) -> Result<(), Error> {
        for container in &self.containers {
            let _ = self.logs(container.0).await;
        }
        Ok(())
    }

    /// start all the containers
    async fn start_all(&mut self) -> Result<(), Error> {
        tracing::trace!("Starting all");
        for k in &self.containers {
            self.start(k.0).await?;
        }

        Ok(())
    }

    /// start the containers
    pub async fn start_containers(&self, containers: Vec<&str>) -> Result<(), Error> {
        for k in containers {
            self.start(k).await?;
        }
        Ok(())
    }

    /// get container ip
    pub fn container_ip(&self, name: &str) -> String {
        let (_id, ip) = self.containers.get(name).unwrap();
        ip.to_string()
    }

    /// get a reference to the container ip
    pub fn container_ip_as_ref(&self, name: &str) -> &Ipv4Addr {
        let (_id, ip) = self.containers.get(name).unwrap();
        ip
    }

    /// check if a container exists
    pub async fn container_exists(&self, name: &str) -> bool {
        let containers = self
            .list_network_containers(self.network_name())
            .await
            .unwrap_or_default();

        self.containers.contains_key(name)
            || containers.iter().any(|c| {
                c.names
                    .clone()
                    .unwrap_or_default()
                    .contains(&name.to_string())
            })
    }

    /// stop all the containers part of the network
    /// returns the last error, if any or Ok
    pub async fn stop_network_containers(&self) -> Result<(), Error> {
        let containers = self.list_network_containers(self.network_name()).await?;

        let stop_tasks = containers
            .into_iter()
            .flat_map(|container| {
                let name = container.names.unwrap_or_default().first().cloned();
                container.id.map(|id| (id, name))
            })
            .map(|(id, name)| async move {
                tracing::trace!("Stopping {name:?}/{id}");
                self.stop_id(&id)
                    .await
                    .inspect_err(|_| {
                        tracing::trace!("Failed to stop {name:?}/{id}");
                    })
                    .inspect(|_| {
                        tracing::trace!("Stopped {name:?}/{id}");
                    })
            })
            .collect::<Vec<_>>();

        join_all(stop_tasks).await.into_iter().collect()
    }

    /// restart all the containers part of the network
    /// returns the last error, if any or Ok
    pub async fn restart_network_containers(&self) -> Result<(), Error> {
        let mut result = Ok(());
        let containers = self.list_network_containers(self.network_name()).await?;
        for container in containers {
            if let Some(id) = container.id {
                if let Err(e) = self.restart_id(&id).await {
                    println!("Failed to restart container id {id:?}");
                    result = Err(e);
                }
            }
        }
        result
    }

    /// inspect the given container
    pub async fn inspect(&self, name: &str) -> Result<ContainerInspectResponse, Error> {
        self.docker
            .inspect_container(self.docker_ref(name), None)
            .await
    }

    /// pause the container; unfortunately, when the API returns it does not
    /// mean that the container indeed is frozen completely, in the sense
    /// that it's not to be assumed that right after a call -- the container
    /// stops responding.
    pub async fn pause(&self, name: &str) -> Result<(), Error> {
        let id = self.containers.get(name).unwrap();
        self.docker.pause_container(id.0.as_str()).await?;

        Ok(())
    }

    /// un_pause the container
    pub async fn thaw(&self, name: &str) -> Result<(), Error> {
        let id = self.containers.get(name).unwrap();
        self.docker.unpause_container(id.0.as_str()).await
    }

    /// explicitly remove all containers
    pub async fn down(&self) {
        self.remove_all().await.unwrap();
    }

    /// Get the network label prefix.
    pub fn label_prefix(&self) -> String {
        format!("{}.name", self.label_prefix)
    }

    /// Run command in container and get the output as a String.
    pub async fn exec<T: Into<String>>(
        &self,
        name: &str,
        command: Vec<T>,
    ) -> Result<(Option<i64>, String), Error> {
        let exec = self
            .docker
            .create_exec(
                self.docker_ref(name),
                CreateExecOptions {
                    cmd: Some(command.into_iter().map(Into::into).collect()),
                    attach_stderr: Some(true),
                    attach_stdout: Some(true),
                    ..Default::default()
                },
            )
            .await?;

        let mut response = String::new();
        if let StartExecResults::Attached { mut output, .. } =
            self.docker.start_exec(&exec.id, None).await?
        {
            while let Some(Ok(msg)) = output.next().await {
                response.push_str(msg.to_string().as_str());
            }
        }
        let exit_code = self.docker.inspect_exec(&exec.id).await?.exit_code;
        Ok((exit_code, response))
    }

    /// Print logs for all containers.
    pub fn print_all_logs(&self) {
        self.containers.keys().for_each(|name| {
            self.print_log(name);
            println!();
        });
    }

    /// Print logs for the given container.
    pub fn print_log(&self, cont: &str) {
        println!("Logs from container '{cont}':");
        if let Ok(o) = std::process::Command::new("docker")
            .args(["logs", self.docker_ref(cont)])
            .output()
        {
            println!("stdout:\n{}", String::from_utf8_lossy(&o.stdout));
            println!("stderr:\n{}", String::from_utf8_lossy(&o.stderr));
        }
        println!("(End of logs from container '{cont}')");
    }

    /// Output logs on drop if there was a panic.
    pub fn logs_on_panic(&self) -> bool {
        self.logs_on_panic
    }
    /// Clear the `logs_on_panic` flag.
    pub fn clear_logs_on_panic(&mut self) {
        self.logs_on_panic = false;
    }
    /// Cleans containers on drop.
    pub fn clean(&self) -> bool {
        self.clean
    }
    /// Cleans containers on drop if there was a panic.
    pub fn clean_on_panic(&self) -> bool {
        self.allow_clean_on_panic
    }
    /// Prune containers on start.
    pub fn prune(&self) -> bool {
        self.prune
    }
}
