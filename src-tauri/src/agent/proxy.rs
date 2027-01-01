// The way out for the jobs' browser window. A public name can point at this computer or at the user's network, and a page can
// ask for such an address in a frame or a picture. So every connection is looked up here, and only public addresses are called.
// shortcut: a proxy the user's own network needs is not used, so there the window cannot load pages. Chain to it if that comes up.
use std::io::{Read, Write, copy};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::Duration;

const HEAD_MAX: usize = 64 * 1024;
const OPEN_MAX: usize = 300;
const NO: &[u8] = b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

fn public4(a: Ipv4Addr) -> bool {
    let o = a.octets();
    !(a.is_private() || a.is_loopback() || a.is_link_local() || a.is_multicast() || a.is_documentation() || o[0] == 0 || o[0] >= 240 || (o[0] == 100 && o[1] & 0xc0 == 64) || o[..3] == [192, 0, 0] || (o[0] == 198 && o[1] & 0xfe == 18))
}

fn public(a: IpAddr) -> bool {
    match a {
        IpAddr::V4(a) => public4(a),
        // Only the public range, without the parts that wrap an old address (6to4 and Teredo).
        IpAddr::V6(a) => match a.to_ipv4_mapped() {
            Some(old) => public4(old),
            None => a.segments()[0] & 0xe000 == 0x2000 && a.segments()[0] != 0x2002 && a.segments()[..2] != [0x2001, 0],
        },
    }
}

fn call(to: &str) -> Option<TcpStream> {
    let all: Vec<SocketAddr> = to.to_socket_addrs().ok()?.collect();
    // One private address is enough to refuse: which one is called would be up to chance.
    if all.iter().any(|a| !public(a.ip())) {
        return None;
    }
    all.iter().find_map(|a| TcpStream::connect_timeout(a, Duration::from_secs(8)).ok())
}

// Where a request goes, and what is sent there first.
fn target(head: &str) -> Option<(String, String)> {
    let (first, rest) = head.split_once("\r\n")?;
    let mut p = first.split(' ');
    let (how, to) = (p.next()?, p.next()?);
    if how == "CONNECT" {
        return Some((to.into(), String::new()));
    }
    let u = reqwest::Url::parse(to).ok().filter(|u| u.scheme() == "http")?;
    let path = match u.query() {
        Some(q) => format!("{}?{q}", u.path()),
        None => u.path().to_string(),
    };
    // One request each, so the next one is looked up again.
    let lines: String = rest.split("\r\n").filter(|l| !l.is_empty() && !["connection:", "proxy-"].iter().any(|h| l.to_lowercase().starts_with(h))).map(|l| format!("{l}\r\n")).collect();
    Some((format!("{}:{}", u.host_str()?, u.port_or_known_default()?), format!("{how} {path} HTTP/1.1\r\n{lines}Connection: close\r\n\r\n")))
}

fn serve(mut from: TcpStream) -> std::io::Result<()> {
    from.set_read_timeout(Some(Duration::from_secs(20)))?;
    let (mut got, mut b) = (Vec::new(), [0u8; 4096]);
    let end = loop {
        if let Some(i) = got.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        let n = from.read(&mut b)?;
        if n == 0 || got.len() > HEAD_MAX {
            return Ok(());
        }
        got.extend(&b[..n]);
    };
    from.set_read_timeout(None)?;
    let Some((to, first)) = target(&String::from_utf8_lossy(&got[..end])) else { return from.write_all(NO) };
    let Some(mut out) = call(&to) else { return from.write_all(NO) };
    if first.is_empty() {
        from.write_all(b"HTTP/1.1 200 OK\r\n\r\n")?;
    }
    out.write_all(first.as_bytes())?;
    out.write_all(&got[end..])?;
    let (mut a, mut z) = (from.try_clone()?, out.try_clone()?);
    let up = std::thread::spawn(move || {
        let _ = copy(&mut a, &mut z);
        let _ = z.shutdown(Shutdown::Write);
    });
    let _ = copy(&mut out, &mut from);
    let _ = from.shutdown(Shutdown::Both);
    let _ = out.shutdown(Shutdown::Both);
    let _ = up.join();
    Ok(())
}

// Starts once, for as long as the app runs. Only this computer can reach it.
pub fn port() -> Result<u16, String> {
    static PORT: OnceLock<Result<u16, String>> = OnceLock::new();
    static OPEN: AtomicUsize = AtomicUsize::new(0);
    PORT.get_or_init(|| {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|e| format!("The Monk AI browser did not open: {e}"))?;
        let port = l.local_addr().map_err(|e| e.to_string())?.port();
        std::thread::spawn(move || {
            for s in l.incoming().flatten() {
                if OPEN.fetch_add(1, SeqCst) >= OPEN_MAX {
                    OPEN.fetch_sub(1, SeqCst);
                    continue;
                }
                std::thread::spawn(move || {
                    let _ = serve(s);
                    OPEN.fetch_sub(1, SeqCst);
                });
            }
        });
        Ok(port)
    })
    .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_addresses() {
        for a in ["127.0.0.1", "10.1.1.1", "192.168.1.1", "172.16.0.1", "169.254.169.254", "100.64.0.1", "0.0.0.0", "224.0.0.1", "255.255.255.255", "::1", "::", "fe80::1", "fd00::1", "::ffff:127.0.0.1", "2002:7f00:1::", "64:ff9b::7f00:1"] {
            assert!(!public(a.parse().unwrap()), "{a}");
        }
        for a in ["93.184.216.34", "1.1.1.1", "2606:4700::1111"] {
            assert!(public(a.parse().unwrap()), "{a}");
        }
    }

    #[test]
    fn this_computer_is_out_of_reach() {
        let mine = TcpListener::bind("127.0.0.1:0").unwrap();
        let p = mine.local_addr().unwrap().port();
        for ask in [format!("CONNECT localhost:{p} HTTP/1.1\r\n\r\n"), format!("GET http://127.0.0.1:{p}/x HTTP/1.1\r\nHost: a\r\n\r\n"), "GET /x HTTP/1.1\r\n\r\n".into()] {
            let mut c = TcpStream::connect(("127.0.0.1", port().unwrap())).unwrap();
            c.write_all(ask.as_bytes()).unwrap();
            let mut said = String::new();
            c.read_to_string(&mut said).unwrap();
            assert!(said.starts_with("HTTP/1.1 403"), "{said}");
        }
        mine.set_nonblocking(true).unwrap();
        assert!(mine.accept().is_err(), "nothing came in");
    }

    #[test]
    fn a_plain_request_is_sent_on_as_one() {
        let (to, first) = target("GET http://example.org/a?q=1 HTTP/1.1\r\nHost: example.org\r\nProxy-Connection: keep-alive\r\nConnection: keep-alive\r\n\r\n").unwrap();
        assert_eq!(to, "example.org:80");
        assert_eq!(first, "GET /a?q=1 HTTP/1.1\r\nHost: example.org\r\nConnection: close\r\n\r\n");
    }
}
