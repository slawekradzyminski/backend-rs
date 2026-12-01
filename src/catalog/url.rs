//! `@HttpUrl` (`HttpUrlValidator`): null and empty pass; otherwise no whitespace or ISO control
//! character, a `java.net.URI` that parses, an `http` or `https` scheme (any case) and a host —
//! the parsed server host, or the raw registry-based authority when the server parse fails, not
//! empty and not starting with `:` or `@`.
//!
//! The parser below is the part of `java.net.URI.Parser` (RFC 2396 with Java's deviations) an
//! absolute hierarchical URI goes through; other schemes fail the validator whatever they parse
//! to. Characters are UTF-16 units, as in Java.

use crate::validation::java_is_whitespace;

const ALPHA: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
const DIGIT: &str = "0123456789";
const MARK: &str = "-_.!~*'()";
const RESERVED: &str = ";/?:@&=+$,[]";

fn is_alpha(c: u16) -> bool {
    c < 128 && ALPHA.as_bytes().contains(&u8::try_from(c).unwrap_or(0))
}

fn is_digit(c: u16) -> bool {
    c < 128 && DIGIT.as_bytes().contains(&u8::try_from(c).unwrap_or(0))
}

fn is_alphanum(c: u16) -> bool {
    is_alpha(c) || is_digit(c)
}

fn in_set(c: u16, set: &str) -> bool {
    c < 128 && set.as_bytes().contains(&u8::try_from(c).unwrap_or(0))
}

fn is_hex(c: u16) -> bool {
    is_digit(c) || (c < 128 && b"abcdefABCDEF".contains(&u8::try_from(c).unwrap_or(0)))
}

fn is_unreserved(c: u16) -> bool {
    is_alphanum(c) || in_set(c, MARK)
}

/// The character classes of `java.net.URI.Parser` used here.
#[derive(Clone, Copy)]
enum Class {
    /// `uric`: reserved, unreserved, escaped.
    Uric,
    /// `path`: pchar, `;`, `/`.
    Path,
    /// `server`: userinfo, alphanum, `-`, `.`, `:`, `@`, `[`, `]`.
    Server,
    /// `reg_name`: unreserved, escaped, `$,;:@&=+`.
    RegName,
    /// `userinfo`: unreserved, escaped, `;:&=+$,`.
    UserInfo,
}

fn matches(class: Class, c: u16) -> bool {
    match class {
        Class::Uric => is_unreserved(c) || in_set(c, RESERVED),
        Class::Path => is_unreserved(c) || in_set(c, ":@&=+$,;/"),
        Class::Server => is_unreserved(c) || in_set(c, ";:&=+$,") || in_set(c, "-.:@[]"),
        Class::RegName => is_unreserved(c) || in_set(c, "$,;:@&=+"),
        Class::UserInfo => is_unreserved(c) || in_set(c, ";:&=+$,"),
    }
}

fn is_iso_control(c: u16) -> bool {
    c <= 0x1F || (0x7F..=0x9F).contains(&c)
}

fn is_space_char(c: u16) -> bool {
    char::from_u32(u32::from(c)).is_some_and(|ch| {
        matches!(
            unicode_general_category::get_general_category(ch),
            unicode_general_category::GeneralCategory::SpaceSeparator
                | unicode_general_category::GeneralCategory::LineSeparator
                | unicode_general_category::GeneralCategory::ParagraphSeparator
        )
    })
}

struct Parser<'a> {
    s: &'a [u16],
}

impl Parser<'_> {
    fn at(&self, p: usize, c: char) -> bool {
        self.s.get(p).is_some_and(|&x| u32::from(x) == c as u32)
    }

    /// `scanEscape`: an escape pair or a visible non-ASCII unit; `Err` for a bad pair.
    fn escape(&self, p: usize, n: usize) -> Result<usize, ()> {
        let c = self.s[p];
        if c == u16::from(b'%') {
            if p + 3 <= n && is_hex(self.s[p + 1]) && is_hex(self.s[p + 2]) {
                return Ok(p + 3);
            }
            return Err(());
        }
        if c > 128 && !is_space_char(c) && !is_iso_control(c) {
            return Ok(p + 1);
        }
        Ok(p)
    }

    /// `scan` over a class that includes escapes.
    fn scan(&self, start: usize, n: usize, class: Class) -> Result<usize, ()> {
        let mut p = start;
        while p < n {
            if matches(class, self.s[p]) {
                p += 1;
                continue;
            }
            let q = self.escape(p, n)?;
            if q > p {
                p = q;
                continue;
            }
            break;
        }
        Ok(p)
    }

    /// `checkChars`: the whole range is in the class.
    fn check(&self, start: usize, end: usize, class: Class) -> Result<(), ()> {
        if self.scan(start, end, class)? == end {
            Ok(())
        } else {
            Err(())
        }
    }

    /// The first index in `start..n` holding one of `stops` (or `n`).
    fn find(&self, start: usize, n: usize, stops: &str) -> usize {
        (start..n).find(|&i| in_set(self.s[i], stops)).unwrap_or(n)
    }

    /// `parseHostname`: the end of the host, `Err` when it is not a hostname.
    fn hostname(&self, start: usize, n: usize) -> Result<usize, ()> {
        let mut p = start;
        let mut last: Option<usize> = None;
        loop {
            let q = (p..n).find(|&i| !is_alphanum(self.s[i])).unwrap_or(n);
            if q <= p {
                break;
            }
            last = Some(p);
            p = q;
            let q = (p..n)
                .find(|&i| !(is_alphanum(self.s[i]) || self.s[i] == u16::from(b'-')))
                .unwrap_or(n);
            if q > p {
                if self.s[q - 1] == u16::from(b'-') {
                    return Err(());
                }
                p = q;
            }
            if !self.at(p, '.') {
                break;
            }
            p += 1;
            if p >= n {
                break;
            }
        }
        if p < n && !self.at(p, ':') {
            return Err(());
        }
        let last = last.ok_or(())?;
        if last > start && !is_alpha(self.s[last]) {
            return Err(());
        }
        Ok(p)
    }

    /// `scanIPv4Address` (strict): the end of a dotted quad followed by the end or `:`.
    fn ipv4(&self, start: usize, n: usize) -> Option<usize> {
        let mut p = start;
        for part in 0..4 {
            let q = (p..n).find(|&i| !is_digit(self.s[i])).unwrap_or(n);
            if q == p || q - p > 3 {
                return None;
            }
            let text = String::from_utf16_lossy(&self.s[p..q]);
            if text.parse::<u32>().ok()? > 255 {
                return None;
            }
            p = q;
            if part < 3 {
                if !self.at(p, '.') {
                    return None;
                }
                p += 1;
            }
        }
        if p < n && !self.at(p, ':') {
            return None;
        }
        Some(p)
    }

    /// `parseServer`: `[userinfo@]host[:port]`; the host, `Err` when it does not parse.
    fn server(&self, start: usize, n: usize) -> Result<String, ()> {
        let mut p = start;
        let q = self.scan(p, n, Class::UserInfo)?;
        if self.at(q, '@') {
            p = q + 1;
        }
        let host_start = p;
        if self.at(p, '[') {
            let close = (p..n).find(|&i| self.s[i] == u16::from(b']')).ok_or(())?;
            let inner = &self.s[p + 1..close];
            if inner.is_empty()
                || !inner
                    .iter()
                    .all(|&c| is_hex(c) || c == u16::from(b':') || c == u16::from(b'.'))
                || !inner.contains(&u16::from(b':'))
            {
                return Err(());
            }
            p = close + 1;
        } else {
            p = match self.ipv4(p, n) {
                Some(end) => end,
                None => self.hostname(p, n)?,
            };
        }
        let host = String::from_utf16_lossy(&self.s[host_start..p]);
        if self.at(p, ':') {
            p += 1;
            p = (p..n).find(|&i| !is_digit(self.s[i])).unwrap_or(n);
        }
        if p < n {
            return Err(());
        }
        Ok(host)
    }

    /// `parseAuthority`: the host (`Some`) of a server-based authority, or the raw authority of
    /// a registry-based one.
    fn authority(&self, start: usize, n: usize) -> Result<String, ()> {
        let server_chars = self.scan(start, n, Class::Server)? == n;
        let reg_chars = self.scan(start, n, Class::RegName)? == n;
        let raw = String::from_utf16_lossy(&self.s[start..n]);
        if reg_chars && !server_chars {
            return Ok(raw);
        }
        if server_chars && let Ok(host) = self.server(start, n) {
            return Ok(host);
        }
        if reg_chars { Ok(raw) } else { Err(()) }
    }
}

/// The host `HttpUrlValidator.hasHost` looks at, `None` when the text is not an absolute
/// hierarchical `http(s)` URI with an authority.
fn http_host(text: &str) -> Option<String> {
    let units: Vec<u16> = text.encode_utf16().collect();
    let parser = Parser { s: &units };
    let n = units.len();
    let colon = parser.find(0, n, "/?#:");
    if !parser.at(colon, ':') || colon == 0 {
        return None;
    }
    if !is_alpha(units[0])
        || !units[1..colon]
            .iter()
            .all(|&c| is_alphanum(c) || in_set(c, "+-."))
    {
        return None;
    }
    let scheme = String::from_utf16_lossy(&units[..colon]).to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let mut p = colon + 1;
    if !(parser.at(p, '/') && parser.at(p + 1, '/')) {
        // Opaque (or a path without authority): no host.
        return None;
    }
    p += 2;
    let q = parser.find(p, n, "/?#");
    let host = if q > p {
        Some(parser.authority(p, q).ok()?)
    } else if q < n {
        None
    } else {
        return None;
    };
    p = q;
    let q = parser.find(p, n, "?#");
    parser.check(p, q, Class::Path).ok()?;
    p = q;
    if parser.at(p, '?') {
        p += 1;
        let q = parser.find(p, n, "#");
        parser.check(p, q, Class::Uric).ok()?;
        p = q;
    }
    if parser.at(p, '#') {
        parser.check(p + 1, n, Class::Uric).ok()?;
    }
    host
}

/// `HttpUrlValidator.isValid`.
#[must_use]
pub(crate) fn is_valid_http_url(value: &str) -> bool {
    if value.is_empty() {
        return true;
    }
    if value
        .chars()
        .any(|c| java_is_whitespace(c) || c <= '\u{1F}' || ('\u{7F}'..='\u{9F}').contains(&c))
    {
        return false;
    }
    http_host(value)
        .is_some_and(|host| !host.is_empty() && !host.starts_with(':') && !host.starts_with('@'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_validate_like_the_java_validator() {
        for ok in [
            "",
            "https://example.com/iphone13.jpg",
            "HTTP://EXAMPLE.COM",
            "http://localhost:8081/images/a.png?x=1#top",
            "http://my_host/x",
            "http://user@host.com",
            "http://zażółć.pl/x",
            "http://1.2.3.4:80/",
            "http://[::1]/",
            "https://picsum.photos/seed/abc/640/480",
            "http://999.1.1.1/",
            "http://@host",
        ] {
            assert!(is_valid_http_url(ok), "{ok}");
        }
        for bad in [
            "not-a-url",
            "ftp://example.com",
            "http:example.com",
            "http:///path",
            "http://",
            "http://exa mple.com",
            "http://example.com/a b",
            "http://example.com/<x>",
            "http://example.com/%zz",
            "http://:80/",
            "/images/iphone.png",
            "javascript:alert(1)",
            "http://ex\u{7f}ample.com",
            "http://example.com#a#b",
            "1http://example.com",
        ] {
            assert!(!is_valid_http_url(bad), "{bad}");
        }
    }
    #[test]
    fn more_urls_accepted() {
        for ok in [
            "https://example.com:8443/a/b?c=d&e=f#frag",
            "HtTpS://a",
            "http://a/%41%42",
            "http://a.b-c.d/~user/file_(1).png",
            "http://[2001:db8::1]:8080/x",
        ] {
            assert!(is_valid_http_url(ok), "{ok}");
        }
    }

    #[test]
    fn more_urls_rejected() {
        for bad in [
            "http",
            "http:",
            "mailto:a@b.com",
            "http://a.com/\tx",
            "http://a.com\n",
            "http://a.com/\u{2028}",
            "http://a.com/\u{0085}",
            " http://a.com",
            "http://[::1",
            "http://a/%4",
            "data:image/png;base64,AAAA",
        ] {
            assert!(!is_valid_http_url(bad), "{bad:?}");
        }
    }
}
