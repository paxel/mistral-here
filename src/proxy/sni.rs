//! The server name of a TLS ClientHello, read from the first bytes a client
//! sends. The sidecar decides from it whether a connection is opened up (a
//! host that gets a key) or passed through untouched.

/// What the first bytes of a connection say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hello {
    /// Not enough bytes yet to decide.
    NeedMore,
    /// Not a TLS handshake: passed through as it is.
    NotTls,
    /// A ClientHello without a readable server name.
    NoName,
    /// The server name the client asks for, lowercased.
    Name(String),
}

/// A cursor over a byte slice that never panics: every read is checked.
struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let s = self.buf.get(self.pos..end)?;
        self.pos = end;
        Some(s)
    }

    fn u8(&mut self) -> Option<u8> {
        self.take(1)?.first().copied()
    }

    fn u16(&mut self) -> Option<usize> {
        let b = self.take(2)?;
        Some(usize::from(u16::from_be_bytes([*b.first()?, *b.get(1)?])))
    }

    fn u24(&mut self) -> Option<usize> {
        let b = self.take(3)?;
        usize::from(*b.first()?)
            .checked_shl(16)?
            .checked_add(usize::from(*b.get(1)?).checked_shl(8)?)?
            .checked_add(usize::from(*b.get(2)?))
    }

    /// A length-prefixed block (`prefix` bytes of length).
    fn block(&mut self, prefix: usize) -> Option<&'a [u8]> {
        let len = match prefix {
            1 => usize::from(self.u8()?),
            2 => self.u16()?,
            _ => self.u24()?,
        };
        self.take(len)
    }
}

/// Read the server name from the start of a connection. Only the first TLS
/// record is looked at; a ClientHello spread over several records counts as
/// one without a name.
pub fn client_hello(buf: &[u8]) -> Hello {
    let Some(&first) = buf.first() else {
        return Hello::NeedMore;
    };
    if first != 0x16 {
        return Hello::NotTls;
    }
    let mut r = Reader::new(buf);
    let header = (|| {
        r.u8()?;
        r.take(2)?;
        r.u16()
    })();
    let Some(record_len) = header else {
        return Hello::NeedMore;
    };
    let Some(record) = buf.get(5..).and_then(|rest| rest.get(..record_len)) else {
        return if record_len > 16 * 1024 {
            Hello::NoName
        } else {
            Hello::NeedMore
        };
    };
    server_name(record).map_or(Hello::NoName, Hello::Name)
}

/// The `server_name` extension of a ClientHello handshake message.
fn server_name(record: &[u8]) -> Option<String> {
    let mut r = Reader::new(record);
    if r.u8()? != 0x01 {
        return None;
    }
    let body = r.block(3)?;
    let mut h = Reader::new(body);
    h.take(2 + 32)?; // client version, random
    h.block(1)?; // session id
    h.block(2)?; // cipher suites
    h.block(1)?; // compression methods
    let extensions = h.block(2)?;
    let mut e = Reader::new(extensions);
    while let (Some(kind), Some(data)) = (e.u16(), e.block(2)) {
        if kind != 0 {
            continue;
        }
        let mut names = Reader::new(Reader::new(data).block(2)?);
        while let (Some(name_type), Some(name)) = (names.u8(), names.block(2)) {
            if name_type == 0 {
                let host = std::str::from_utf8(name).ok()?;
                if host.is_empty()
                    || !host
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
                {
                    return None;
                }
                return Some(host.to_ascii_lowercase());
            }
        }
        return None;
    }
    None
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A minimal ClientHello record asking for `host`.
    pub(crate) fn hello_for(host: &str) -> Vec<u8> {
        let name = host.as_bytes();
        let mut sni = vec![0u8];
        sni.extend(u16::try_from(name.len()).unwrap().to_be_bytes());
        sni.extend(name);
        let mut list = u16::try_from(sni.len()).unwrap().to_be_bytes().to_vec();
        list.extend(sni);
        let mut ext = vec![0, 0];
        ext.extend(u16::try_from(list.len()).unwrap().to_be_bytes());
        ext.extend(list);
        let mut body = vec![3, 3];
        body.extend([7u8; 32]);
        body.push(0); // session id
        body.extend([0, 2, 0x13, 0x01]); // one cipher suite
        body.extend([1, 0]); // null compression
        body.extend(u16::try_from(ext.len()).unwrap().to_be_bytes());
        body.extend(ext);
        let mut hs = vec![1u8];
        let len = u32::try_from(body.len()).unwrap();
        hs.extend(&len.to_be_bytes()[1..]);
        hs.extend(body);
        let mut rec = vec![0x16, 3, 1];
        rec.extend(u16::try_from(hs.len()).unwrap().to_be_bytes());
        rec.extend(hs);
        rec
    }

    #[test]
    fn reads_the_server_name() {
        assert_eq!(
            client_hello(&hello_for("API.Mistral.ai")),
            Hello::Name("api.mistral.ai".into())
        );
    }

    #[test]
    fn waits_for_the_whole_record_and_tells_other_protocols_apart() {
        let full = hello_for("github.com");
        assert_eq!(client_hello(&full[..3]), Hello::NeedMore);
        assert_eq!(client_hello(&full[..full.len() - 1]), Hello::NeedMore);
        assert_eq!(client_hello(&[]), Hello::NeedMore);
        assert_eq!(client_hello(b"SSH-2.0-OpenSSH"), Hello::NotTls);
        assert_eq!(client_hello(b"GET / HTTP/1.1\r\n"), Hello::NotTls);
    }

    #[test]
    fn garbage_after_the_record_header_has_no_name() {
        assert_eq!(client_hello(&[0x16, 3, 1, 0, 4, 9, 9, 9, 9]), Hello::NoName);
        let mut bad = hello_for("a b");
        bad.truncate(bad.len());
        assert_eq!(client_hello(&bad), Hello::NoName);
    }
}
