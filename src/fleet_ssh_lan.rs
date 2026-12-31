//! The way ssh takes between two machines of one local network: the LAN first, the registered
//! address when the LAN does not answer (#54).
//!
//! Two hosts are on one LAN when they are registered with the same capability `lan-<name>`. In
//! `~/.ssh/claudecat.conf` the entry of such a host has a `ProxyCommand` that runs
//! `claudecat fleet ssh dial`, which connects and then only passes bytes. ssh goes on checking the
//! host key under the registered address, so another machine at the LAN address is refused.

use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::os::fd::{AsFd, AsRawFd};
use std::path::Path;
use std::time::Duration;

use crate::fleet_tmux::{run_bounded, BoundedOutcome};

const CAPABILITY: &str = "lan-";
/// Finding the address and connecting to it: together what a LAN that does not answer costs.
const LOOKUP: Duration = Duration::from_millis(1000);
const LAN_CONNECT: Duration = Duration::from_millis(800);
const CONNECT: Duration = Duration::from_secs(30);
/// How long the other end may still send once there is no more input.
const LINGER: Duration = Duration::from_secs(10);
/// A WSL without a resolver for `.local` has the Windows around it ask.
const WINDOWS_PING: &str = "/mnt/c/Windows/System32/ping.exe";

pub(crate) fn share_a_lan(a: &[String], b: &[String]) -> bool {
    a.iter()
        .any(|cap| cap.starts_with(CAPABILITY) && b.contains(cap))
}

/// The name a machine answers to on its LAN.
fn lan_name(host: &str) -> String {
    let host = host.to_ascii_lowercase();
    format!("{}.local", host.strip_suffix(".local").unwrap_or(&host))
}

/// What ssh is to run to reach `host`, by the claudecat at `program`. ssh gives the line to a
/// shell and reads `%` itself, so a path that would need quoting is refused.
pub(crate) fn proxy_command(program: &Path, host: &str) -> Result<String, String> {
    let plain = |s: &str| {
        s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._+-".contains(c))
    };
    let path = program
        .to_str()
        .filter(|p| p.starts_with('/') && plain(p))
        .ok_or_else(|| {
            format!(
                "claudecat is at {}, a path that cannot stand in an SSH config",
                program.display()
            )
        })?;
    Ok(format!("{path}{DIAL}{} %h %p", lan_name(host)))
}

const DIAL: &str = " fleet ssh dial ";

/// Whether a `ProxyCommand` is one of ours, by whichever claudecat.
pub(crate) fn is_ours(command: &str) -> bool {
    command.split_once(DIAL).is_some_and(|(program, rest)| {
        program.starts_with('/') && program.ends_with("/claudecat") && rest.ends_with(" %h %p")
    })
}

/// An address a home or office network gives out. Not 100.64.0.0/10: that is the tailnet, which
/// a name may lead to as well.
fn of_a_lan(ip: Ipv4Addr) -> bool {
    ip.is_private() || ip.is_link_local()
}

/// The address in brackets in the first line of Windows' ping, the same in every language.
fn address_ping_names(said: &str) -> Option<Ipv4Addr> {
    said.split('[')
        .skip(1)
        .find_map(|rest| rest.split_once(']')?.0.parse().ok())
}

fn lan_address(name: &str) -> Option<Ipv4Addr> {
    if Path::new(WINDOWS_PING).exists() {
        // its exit code says only whether the ping was answered, which a firewall may prevent
        let args = ["-4", "-n", "1", "-w", "1", name];
        return match run_bounded(WINDOWS_PING, &args, LOOKUP) {
            BoundedOutcome::Ran(_, said) => address_ping_names(&said),
            _ => None,
        }
        .filter(|ip| of_a_lan(*ip));
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let name = name.to_owned();
    // left behind when it takes too long: the resolver has no deadline of its own
    std::thread::spawn(move || {
        let found = (name.as_str(), 0).to_socket_addrs().ok();
        let _ = tx.send(found.and_then(|mut all| {
            all.find_map(|a| match a {
                SocketAddr::V4(a) if of_a_lan(*a.ip()) => Some(*a.ip()),
                _ => None,
            })
        }));
    });
    rx.recv_timeout(LOOKUP).ok().flatten()
}

/// Connected to `lan`, or else to `host`.
fn connect(lan: Option<SocketAddr>, host: &str, port: u16) -> io::Result<TcpStream> {
    if let Some(stream) = lan.and_then(|a| TcpStream::connect_timeout(&a, LAN_CONNECT).ok()) {
        return Ok(stream);
    }
    let mut last = io::Error::new(io::ErrorKind::NotFound, "no address");
    for address in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&address, CONNECT) {
            Ok(stream) => return Ok(stream),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// As ssh does for a connection of its own, so that one whose other end is gone does end.
fn keep_alive(stream: &TcpStream) {
    let on: libc::c_int = 1;
    // SAFETY: the descriptor is open, and the value outlives the call and has the size given.
    unsafe {
        libc::setsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_KEEPALIVE,
            std::ptr::from_ref(&on).cast(),
            std::mem::size_of_val(&on) as libc::socklen_t,
        );
    }
}

/// Every byte as it comes, until there are no more. Not `io::copy`: on Linux that splices a socket
/// to a pipe, and the first few bytes, all a server sends before it is answered, never came out.
fn pass(from: &mut impl Read, to: &mut impl Write) -> io::Result<()> {
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        match from.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(n) => to.write_all(&buffer[..n])?,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// `claudecat fleet ssh dial <name on the LAN> <host> <port>`: stdin and stdout are the
/// connection, until the other end closes it.
pub(crate) fn dial(name: &str, host: &str, port: u16) -> Result<(), String> {
    let lan = lan_address(name).map(|ip| SocketAddr::from((ip, port)));
    let failed = |e: io::Error| format!("connect to host {host} port {port}: {e}");
    let stream = connect(lan, host, port).map_err(failed)?;
    let _ = stream.set_nodelay(true);
    keep_alive(&stream);
    // the descriptors themselves: std's stdout holds back what has no line end yet
    let own = |fd: io::Result<std::os::fd::OwnedFd>| fd.map(File::from).map_err(failed);
    let mut input = own(io::stdin().as_fd().try_clone_to_owned())?;
    let mut output = own(io::stdout().as_fd().try_clone_to_owned())?;
    let mut to = stream.try_clone().map_err(failed)?;
    std::thread::spawn(move || {
        let _ = pass(&mut input, &mut to);
        let _ = to.shutdown(Shutdown::Write);
        // ssh is gone: the server ends on this, and one that cannot be reached any more does not
        // keep this process
        std::thread::sleep(LINGER);
        std::process::exit(0);
    });
    pass(&mut &stream, &mut output)
        .map_err(|e| format!("connection to host {host} port {port}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn only_the_same_lan_capability_makes_one_lan() {
        let caps = |c: &[&str]| c.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert!(share_a_lan(
            &caps(&["gpu", "lan-home"]),
            &caps(&["lan-home"])
        ));
        assert!(!share_a_lan(&caps(&["lan-home"]), &caps(&["lan-office"])));
        assert!(!share_a_lan(&caps(&["gpu"]), &caps(&["gpu"])));
        assert!(!share_a_lan(&[], &[]));
    }

    #[test]
    fn the_command_names_the_host_on_its_lan_and_is_known_again() {
        let made = |p: &str, h: &str| proxy_command(Path::new(p), h);
        let command = made("/home/a/.cargo/bin/claudecat", "BoxA").unwrap();
        assert_eq!(
            command,
            "/home/a/.cargo/bin/claudecat fleet ssh dial boxa.local %h %p"
        );
        assert!(is_ours(&command));
        assert!(made("/c/claudecat", "Mac.local")
            .unwrap()
            .contains(" mac.local "));
        for other in [
            "none",
            "nc %h %p",
            "/usr/bin/nc -x proxy %h %p",
            "/opt/wrapper fleet ssh dial box.local %h %p",
        ] {
            assert!(!is_ours(other), "{other}");
        }
        for bad in ["claudecat", "/a b/claudecat", "/a%h/claudecat", "/a;b"] {
            assert!(made(bad, "a").is_err(), "{bad}");
        }
    }

    #[test]
    fn the_address_is_read_from_pings_header_and_a_tailnet_one_is_no_lan() {
        let read = |s: &str| address_ping_names(s).map(|ip| ip.to_string());
        let said = "\r\nPinging boxa.local [192.168.1.102] with 32 bytes of data:\r\nRequest timed out.\r\n";
        assert_eq!(read(said).as_deref(), Some("192.168.1.102"));
        assert_eq!(read("Ping request could not find host boxa.local."), None);
        let lan = |s: &str| of_a_lan(s.parse().unwrap());
        assert!(lan("192.168.1.102") && lan("10.0.0.2") && lan("172.16.0.1"));
        assert!(!lan("100.69.52.22") && !lan("127.0.0.1") && !lan("8.8.8.8"));
    }

    /// The LAN when it answers, and the registered address when it refuses or is not known.
    #[test]
    fn the_lan_comes_first_and_the_registered_address_when_it_fails() {
        let (lan, registered) = (
            TcpListener::bind("127.0.0.1:0").unwrap(),
            TcpListener::bind("127.0.0.1:0").unwrap(),
        );
        let (lan_at, at) = (lan.local_addr().unwrap(), registered.local_addr().unwrap());
        let reached = |lan| {
            connect(lan, "127.0.0.1", at.port())
                .unwrap()
                .peer_addr()
                .unwrap()
        };
        assert_eq!(reached(Some(lan_at)), lan_at);
        assert_eq!(reached(None), at);
        // not the port of a listener that was closed: another test may have been given it since
        let refuses = SocketAddr::from(([127, 0, 0, 1], 1));
        assert_eq!(reached(Some(refuses)), at);
    }
}
