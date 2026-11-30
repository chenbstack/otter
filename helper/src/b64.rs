//! base64:URL 安全无补位(JWS 用)、标准带补位(PEM、阿里云签名用)。解码两种字母表都收,忽略空白和 `=`。
const STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn enc(t: &[u8; 64], data: &[u8], pad: bool) -> String {
    let mut o = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        o.push(t[(n >> 18) as usize & 63] as char);
        o.push(t[(n >> 12) as usize & 63] as char);
        if c.len() > 1 {
            o.push(t[(n >> 6) as usize & 63] as char);
        } else if pad {
            o.push('=');
        }
        if c.len() > 2 {
            o.push(t[n as usize & 63] as char);
        } else if pad {
            o.push('=');
        }
    }
    o
}

pub fn url(data: &[u8]) -> String {
    enc(URL, data, false)
}

pub fn std(data: &[u8]) -> String {
    enc(STD, data, true)
}

pub fn decode(s: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for b in s.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' | b' ' | b'\n' | b'\r' | b'\t' => continue,
            _ => return Err(format!("base64 里有非法字符 {:?}", b as char)),
        };
        acc = acc << 6 | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc4648_vectors() {
        for (i, o) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foob", "Zm9vYg=="), ("fooba", "Zm9vYmE="), ("foobar", "Zm9vYmFy")] {
            assert_eq!(std(i.as_bytes()), o);
            assert_eq!(decode(o).unwrap(), i.as_bytes());
            assert_eq!(url(i.as_bytes()), o.trim_end_matches('='));
        }
    }

    #[test]
    fn url_alphabet() {
        assert_eq!(url(&[0xfb, 0xff, 0xfe]), "-__-");
        assert_eq!(std(&[0xfb, 0xff, 0xfe]), "+//+");
        assert_eq!(decode("-__-").unwrap(), vec![0xfb, 0xff, 0xfe]);
        assert!(decode("a$b").is_err());
    }
}
