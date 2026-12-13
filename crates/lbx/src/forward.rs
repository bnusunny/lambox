//! `lbx port-forward`: listen on this machine's loopback and carry each connection to a port
//! inside the VM through the daemon's tunnel. The listener binds `127.0.0.1` only: the VM's
//! service becomes reachable by local processes, not by other machines.

use lambox::{Daemon, Error, Result};
use tokio::net::TcpListener;

/// `[LOCAL:]REMOTE`; a missing LOCAL means the same number as REMOTE.
pub fn parse(spec: &str) -> Result<(u16, u16)> {
    let port = |s: &str| {
        s.parse::<u16>()
            .map_err(|_| Error::Invalid(format!("{s:?} is not a port")))
    };
    match spec.split_once(':') {
        Some((local, remote)) => Ok((port(local)?, port(remote).and_then(nonzero)?)),
        None => {
            let p = port(spec).and_then(nonzero)?;
            Ok((p, p))
        }
    }
}

fn nonzero(p: u16) -> Result<u16> {
    if p == 0 {
        Err(Error::Invalid("the VM port cannot be 0".into()))
    } else {
        Ok(p)
    }
}

pub async fn run(daemon: Daemon, local: u16, remote: u16) -> Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", local))
        .await
        .map_err(|e| Error::Invalid(format!("cannot listen on 127.0.0.1:{local}: {e}")))?;
    let bound = listener.local_addr()?;
    eprintln!("Forwarding {bound} -> 127.0.0.1:{remote} in the VM. Ctrl-C stops.");
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (mut conn, peer) = accepted?;
                let daemon = daemon.clone();
                // Each connection opens its own tunnel, so the forward outlives a suspend of the
                // VM. A connection that fails is reset, so the client sees the failure and not a
                // clean, short end.
                tokio::spawn(async move {
                    match daemon.tcp_open(remote).await {
                        Ok(tunnel) => {
                            let (rx, tx) = conn.split();
                            if let Err(e) = tunnel.relay_io(rx, tx).await {
                                eprintln!("lbx: {peer}: {e}");
                                let _ = conn.set_zero_linger();
                            }
                        }
                        Err(e) => {
                            eprintln!("lbx: {peer}: cannot reach port {remote} in the VM: {e}");
                            let _ = conn.set_zero_linger();
                        }
                    }
                });
            }
            _ = tokio::signal::ctrl_c() => return Ok(()),
            () = crate::signals::terminate() => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specs_name_a_local_and_a_remote_port() {
        assert_eq!(parse("8080").unwrap(), (8080, 8080));
        assert_eq!(parse("0:5432").unwrap(), (0, 5432));
        assert_eq!(parse("15432:5432").unwrap(), (15432, 5432));
        assert!(parse("5432:0").is_err());
        assert!(parse("x:1").is_err());
        assert!(parse("70000").is_err());
    }
}
