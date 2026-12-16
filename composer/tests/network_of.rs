//! A container joined to another's network namespace, as a pod's containers share theirs.

use composer::{Binary, Builder, ContainerSpec};
use std::{net::SocketAddr, time::Duration};

/// The port the joined container serves on.
const PORT: u16 = 8080;

/// A binary of the test's own environment, which the containers run from the host's /nix.
fn binary(name: &str, args: Vec<&str>) -> Binary {
    Binary::from_path(Binary::which(name).expect(name)).with_args(args)
}

#[tokio::test]
async fn a_joined_container_is_served_at_its_peers_address() {
    composer::initialize(env!("CARGO_MANIFEST_DIR"));
    let name = "composer-network-of";
    let test = Builder::new()
        .name(name)
        .network("10.42.0.0/16")
        .unwrap()
        .add_container_bin("peer", binary("sleep", vec!["infinity"]))
        // Added after its peer, as it has to be, and served on the peer's address.
        .add_container_spec(
            ContainerSpec::from_binary(
                "joined",
                binary(
                    "python3",
                    vec!["-m", "http.server", "8080", "--bind", "0.0.0.0"],
                ),
            )
            .with_network_of("peer"),
        )
        .with_clean(true)
        // Started here, the peer first: autorun starts containers in no given order.
        .autorun(false)
        .build()
        .await
        .unwrap();

    // It has no address of its own: it is reported at its peer's.
    assert_eq!(test.container_ip("joined"), test.container_ip("peer"));
    let mode = test.inspect("joined").await.unwrap().host_config.unwrap();
    let peer = test.inspect("peer").await.unwrap().id.unwrap();
    assert_eq!(mode.network_mode, Some(format!("container:{peer}")));

    test.start("peer").await.unwrap();
    test.start("joined").await.unwrap();

    // What it serves is at the peer's address.
    let at: SocketAddr = format!("{}:{PORT}", test.container_ip("peer"))
        .parse()
        .unwrap();
    let mut served = false;
    for _ in 0..100 {
        if tokio::net::TcpStream::connect(at).await.is_ok() {
            served = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(served, "nothing served at {}", at);

    // It is not on the network, yet removing the network's containers finds it.
    test.remove_network_containers(name).await.unwrap();
    for container in ["peer", "joined"] {
        assert!(
            test.inspect(container).await.is_err(),
            "{} is still there",
            container
        );
    }
}
