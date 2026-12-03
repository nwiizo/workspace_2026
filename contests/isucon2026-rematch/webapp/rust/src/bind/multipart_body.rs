use std::ops::Range;

use bytes::{Bytes, BytesMut};
use memchr::memmem;

pub(super) struct SlicedBody {
    pub headers: Bytes,
    pub fields: Vec<Range<usize>>,
}

/// Separate ordinary CRLF-delimited fields without copying their payloads.
/// Multer still parses every header. Unusual framing uses the original body.
pub(super) fn split(body: &Bytes, boundary: &str) -> Option<SlicedBody> {
    // These are fast-path limits only; they do not reject larger requests.
    if boundary.is_empty() || boundary.len() > 70 {
        return None;
    }
    let opening = format!("--{boundary}\r\n");
    let marker = format!("\r\n--{boundary}");
    let finder = memmem::Finder::new(marker.as_bytes());
    let mut headers = BytesMut::with_capacity(512);
    let mut fields = Vec::new();
    let mut cursor = 0;
    loop {
        if !body.get(cursor..)?.starts_with(opening.as_bytes()) || fields.len() >= 1024 {
            return None;
        }
        let header_start = cursor + opening.len();
        let data_start = header_start + memmem::find(body.get(header_start..)?, b"\r\n\r\n")? + 4;
        if headers.len() + data_start - cursor > 64 * 1024 {
            return None;
        }
        let data_end = data_start + finder.find(body.get(data_start..)?)?;
        let ending = body.get(data_end + marker.len()..)?;
        headers.extend_from_slice(&body[cursor..data_start]);
        fields.push(data_start..data_end);
        if ending == b"--" || ending == b"--\r\n" {
            headers.extend_from_slice(&body[data_end..]);
            return Some(SlicedBody {
                headers: headers.freeze(),
                fields,
            });
        }
        if !ending.starts_with(b"\r\n") {
            // In particular, never skip a full boundary prefix embedded in data:
            // Multer recognizes that first prefix too, even if its suffix is bad.
            return None;
        }
        headers.extend_from_slice(b"\r\n");
        cursor = data_end + 2;
    }
}
