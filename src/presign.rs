//! URLs firmadas de S3 (SigV4) para subir un respaldo y entregar su descarga,
//! sin SDK: el objeto viaja directo entre el servidor, el bucket y el cliente.

use aws_lc_rs::{digest, hmac};
use chrono::{DateTime, Utc};

pub struct Bucket<'a> {
    /// `https://s3.<region>.wasabisys.com`
    pub endpoint: &'a str,
    pub region: &'a str,
    pub bucket: &'a str,
    pub access_key: &'a str,
    pub secret_key: &'a str,
}

/// URL para `method` sobre `key` (ruta con estilo de bucket en el path),
/// válida `seconds` segundos.
pub fn url(b: &Bucket, method: &str, key: &str, seconds: u32, now: DateTime<Utc>) -> String {
    let (scheme, host) = b
        .endpoint
        .split_once("://")
        .unwrap_or(("https", b.endpoint));
    let host = host.trim_end_matches('/');
    let path = format!("/{}/{}", b.bucket, encode(key, true));
    format!(
        "{scheme}://{host}{}",
        sign(b, method, host, &path, seconds, now)
    )
}

fn sign(
    b: &Bucket,
    method: &str,
    host: &str,
    path: &str,
    seconds: u32,
    now: DateTime<Utc>,
) -> String {
    let date = now.format("%Y%m%d").to_string();
    let stamp = now.format("%Y%m%dT%H%M%SZ").to_string();
    let scope = format!("{date}/{}/s3/aws4_request", b.region);
    let query = format!(
        "X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential={}&X-Amz-Date={stamp}&X-Amz-Expires={seconds}&X-Amz-SignedHeaders=host",
        encode(&format!("{}/{scope}", b.access_key), false)
    );
    let canonical = format!("{method}\n{path}\n{query}\nhost:{host}\n\nhost\nUNSIGNED-PAYLOAD");
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}",
        hex(digest::digest(&digest::SHA256, canonical.as_bytes()).as_ref())
    );
    let mut key = mac(format!("AWS4{}", b.secret_key).as_bytes(), &date);
    for part in [b.region, "s3", "aws4_request"] {
        key = mac(&key, part);
    }
    format!(
        "{path}?{query}&X-Amz-Signature={}",
        hex(&mac(&key, &to_sign))
    )
}

fn mac(key: &[u8], data: &str) -> Vec<u8> {
    hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), data.as_bytes())
        .as_ref()
        .to_vec()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn encode(value: &str, keep_slash: bool) -> String {
    value
        .bytes()
        .map(|c| match c {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (c as char).to_string()
            }
            b'/' if keep_slash => "/".to_string(),
            _ => format!("%{c:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    /// El ejemplo de «query string authentication» de la documentación de S3.
    #[test]
    fn matches_the_documented_example() {
        let bucket = Bucket {
            endpoint: "https://examplebucket.s3.amazonaws.com",
            region: "us-east-1",
            bucket: "examplebucket",
            access_key: "AKIAIOSFODNN7EXAMPLE",
            secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        };
        let now = Utc.with_ymd_and_hms(2013, 5, 24, 0, 0, 0).unwrap();
        let signed = sign(
            &bucket,
            "GET",
            "examplebucket.s3.amazonaws.com",
            "/test.txt",
            86400,
            now,
        );
        assert!(signed.ends_with(
            "X-Amz-Signature=aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"
        ));
    }
}
