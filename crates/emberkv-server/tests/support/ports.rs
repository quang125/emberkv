use std::io;
use std::net::{Ipv4Addr, TcpListener};

/// Binds a contiguous loopback range, keeping it reserved in the returned listeners.
pub fn bind_consecutive(count: u16) -> (Vec<TcpListener>, u16) {
    assert!(count > 0);
    for _ in 0..500 {
        let first = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind ephemeral port");
        let base = first.local_addr().expect("listener address").port();
        let Some(last) = base.checked_add(count - 1) else {
            continue;
        };
        let listeners = std::iter::once(Ok(first))
            .chain((base..last).map(|port| TcpListener::bind((Ipv4Addr::LOCALHOST, port + 1))))
            .collect::<io::Result<Vec<_>>>();
        match listeners {
            Ok(listeners) => return (listeners, base),
            Err(err) if err.kind() == io::ErrorKind::AddrInUse => continue,
            Err(err) => panic!("cannot bind {count} loopback ports starting at {base}: {err}"),
        }
    }
    panic!("cannot bind {count} consecutive loopback ports");
}
