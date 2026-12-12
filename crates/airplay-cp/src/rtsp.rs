use std::collections::HashMap;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum RtspError {
    #[error("incomplete RTSP frame")]
    Incomplete,
    #[error("malformed RTSP request line")]
    MalformedRequestLine,
}

/// Minimal zero-dependency AirPlay RTSP/1.0 message frame used on port 7000 & reverse event channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtspRequest {
    pub method: String,
    pub uri: String,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl RtspRequest {
    pub fn parse(buf: &[u8]) -> Result<(Self, usize), RtspError> {
        let header_end = buf
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or(RtspError::Incomplete)?;

        let header_bytes = &buf[..header_end];
        let header_str =
            std::str::from_utf8(header_bytes).map_err(|_| RtspError::MalformedRequestLine)?;

        let mut lines = header_str.split("\r\n");
        let req_line = lines.next().ok_or(RtspError::MalformedRequestLine)?;
        let mut parts = req_line.split_whitespace();
        let method = parts
            .next()
            .ok_or(RtspError::MalformedRequestLine)?
            .to_string();
        let uri = parts
            .next()
            .ok_or(RtspError::MalformedRequestLine)?
            .to_string();

        let mut headers = HashMap::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }

        let content_len: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);

        let body_start = header_end + 4;
        let total_len = body_start + content_len;
        if buf.len() < total_len {
            return Err(RtspError::Incomplete);
        }

        Ok((
            Self {
                method,
                uri,
                headers,
                body: buf[body_start..total_len].to_vec(),
            },
            total_len,
        ))
    }

    pub fn parse_all(buf: &[u8]) -> (Vec<Self>, Vec<u8>) {
        let mut out = Vec::new();
        let mut offset = 0;
        while offset < buf.len() {
            match Self::parse(&buf[offset..]) {
                Ok((req, consumed)) => {
                    out.push(req);
                    offset += consumed;
                }
                Err(RtspError::Incomplete) => break,
                Err(RtspError::MalformedRequestLine) => {
                    offset += 1;
                }
            }
        }
        (out, buf[offset..].to_vec())
    }

    pub fn cseq(&self) -> &str {
        self.headers.get("cseq").map(|s| s.as_str()).unwrap_or("0")
    }
}

pub fn build_rtsp_response(
    req: &RtspRequest,
    status: u16,
    content_type: Option<&str>,
    body: &[u8],
) -> Vec<u8> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        470 => "Connection Authorization Required",
        500 => "Internal Server Error",
        _ => "Error",
    };
    let mut head = format!("RTSP/1.0 {status} {reason}\r\nCSeq: {}\r\n", req.cseq());
    if let Some(ct) = content_type {
        head.push_str(&format!("Content-Type: {ct}\r\n"));
    }
    if !body.is_empty() {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");

    let mut out = head.into_bytes();
    out.extend_from_slice(body);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_airplay_rtsp_info_request() {
        let raw = b"GET /info RTSP/1.0\r\nCSeq: 1\r\nContent-Length: 4\r\n\r\ntest";
        let (req, consumed) = RtspRequest::parse(raw).unwrap();
        assert_eq!(consumed, raw.len());
        assert_eq!(req.method, "GET");
        assert_eq!(req.uri, "/info");
        assert_eq!(req.cseq(), "1");
        assert_eq!(req.body, b"test");
    }
}
