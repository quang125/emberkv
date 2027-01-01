use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::net::{Ipv4Addr, TcpListener};

/// Ports to choose from. Linux gives outgoing connections ports from 32768 on,
/// so none of them can take one of these between the moment a test lets go of
/// it and the moment its server listens.
const FIRST: u16 = 20_000;
const COUNT: u16 = 12_000;

/// Binds a contiguous loopback range, keeping it reserved in the returned listeners.
pub fn bind_consecutive(count: u16) -> (Vec<TcpListener>, u16) {
    assert!(count > 0 && count <= COUNT);
    for _ in 0..500 {
        // A random start keeps test processes that run at once apart.
        let random = RandomState::new().build_hasher().finish();
        let base = FIRST + (random % u64::from(COUNT - count + 1)) as u16;
        let listeners = (base..base + count)
            .map(|port| TcpListener::bind((Ipv4Addr::LOCALHOST, port)))
            .collect::<io::Result<Vec<_>>>();
        match listeners {
            Ok(listeners) => return (listeners, base),
            Err(err) if err.kind() == io::ErrorKind::AddrInUse => continue,
            Err(err) => panic!("cannot bind {count} loopback ports starting at {base}: {err}"),
        }
    }
    panic!("cannot bind {count} consecutive loopback ports");
}
