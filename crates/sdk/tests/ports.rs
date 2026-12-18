//! `SurfnetBuilder::rpc_port` and `SurfnetBuilder::ws_port` bind fixed ports,
//! so a surfnet can stand in for a validator on `8899`/`8900`.

use std::{net::TcpListener, sync::mpsc, time::Duration};

use surfpool_sdk::{Surfnet, SurfnetError, SurfnetResult};

/// Two distinct free ports. Both listeners are held until both ports are read.
fn free_ports() -> (u16, u16) {
    let first = TcpListener::bind("127.0.0.1:0").unwrap();
    let second = TcpListener::bind("127.0.0.1:0").unwrap();
    (
        first.local_addr().unwrap().port(),
        second.local_addr().unwrap().port(),
    )
}

/// Starts a surfnet on another thread, so a startup that never returns fails
/// the test instead of hanging it.
fn start_with_ports(rpc_port: u16, ws_port: u16) -> SurfnetResult<Surfnet> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let result = runtime.block_on(
            Surfnet::builder()
                .rpc_port(rpc_port)
                .ws_port(ws_port)
                .start(),
        );
        let _ = tx.send(result);
    });
    rx.recv_timeout(Duration::from_secs(60))
        .expect("surfnet startup did not return")
}

#[test]
fn fixed_ports_serve_rpc_and_websocket() {
    let (rpc_port, ws_port) = free_ports();

    let mut surfnet = start_with_ports(rpc_port, ws_port).unwrap();

    assert_eq!(surfnet.rpc_url(), format!("http://127.0.0.1:{rpc_port}"));
    assert_eq!(surfnet.ws_url(), format!("ws://127.0.0.1:{ws_port}"));
    surfnet.rpc_client().get_version().unwrap();
    std::net::TcpStream::connect(("127.0.0.1", ws_port)).unwrap();
    surfnet.stop().unwrap();
}

#[test]
fn rpc_port_in_use_aborts_startup() {
    let squatter = TcpListener::bind("127.0.0.1:0").unwrap();
    let rpc_port = squatter.local_addr().unwrap().port();

    match start_with_ports(rpc_port, 0) {
        Err(SurfnetError::Aborted(message)) => {
            assert!(message.contains("already in use"), "{message}")
        }
        Err(other) => panic!("expected an aborted startup, got {other}"),
        Ok(_) => panic!("expected an aborted startup, got a running surfnet"),
    }
}

#[test]
fn ws_port_in_use_aborts_startup() {
    let squatter = TcpListener::bind("127.0.0.1:0").unwrap();
    let ws_port = squatter.local_addr().unwrap().port();

    match start_with_ports(0, ws_port) {
        Err(SurfnetError::Aborted(message)) => {
            assert!(message.contains("already in use"), "{message}")
        }
        Err(other) => panic!("expected an aborted startup, got {other}"),
        Ok(_) => panic!("expected an aborted startup, got a running surfnet"),
    }
}
