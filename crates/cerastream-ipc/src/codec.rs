//! NDJSON framing for the control socket (ADR-0002 §1).
//!
//! Exactly one compact UTF-8 JSON value per `\n`. A per-line cap of
//! [`MAX_LINE_BYTES`](crate::constants::MAX_LINE_BYTES) (1 MiB) bounds memory: a
//! line longer than the cap is a **fatal framing error** that closes the
//! connection. A within-cap line that is not valid JSON-RPC is **recoverable** —
//! the server answers with a `-32700` parse error and keeps the connection open
//! (a single malformed line must not drop a healthy subscriber).

use tokio::io::AsyncRead;
use tokio_util::codec::{FramedRead, LinesCodec};

use crate::constants::MAX_LINE_BYTES;
use crate::protocol::Request;

/// Build a length-capped NDJSON line reader over an async byte source. Yields one
/// `String` per `\n`; a line exceeding [`MAX_LINE_BYTES`] yields
/// `LinesCodecError::MaxLineLengthExceeded` (treated as fatal by the server).
#[must_use]
pub fn line_reader<R: AsyncRead>(read: R) -> FramedRead<R, LinesCodec> {
    FramedRead::new(read, LinesCodec::new_with_max_length(MAX_LINE_BYTES))
}

/// Outcome of parsing one framed line as a JSON-RPC request.
#[derive(Debug)]
pub enum ParsedLine {
    /// A well-formed JSON-RPC request.
    Request(Box<Request>),
    /// The line parsed as JSON but is not a valid JSON-RPC request, or is not
    /// JSON at all. Recoverable: answer with a parse error, keep the connection.
    Malformed(String),
}

/// Parse one framed line into a [`Request`], classifying failures as recoverable
/// [`ParsedLine::Malformed`]. Empty/whitespace-only lines are malformed.
#[must_use]
pub fn parse_request(line: &str) -> ParsedLine {
    match serde_json::from_str::<Request>(line) {
        Ok(req) => ParsedLine::Request(Box::new(req)),
        Err(e) => ParsedLine::Malformed(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use tokio_util::codec::LinesCodecError;

    #[tokio::test]
    async fn splits_multiple_ndjson_lines() {
        let input = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"stop\"}\n\
                      {\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"set-bitrate\",\"params\":{\"max_bitrate\":6000}}\n";
        let mut reader = line_reader(&input[..]);

        let l1 = reader.next().await.unwrap().unwrap();
        let l2 = reader.next().await.unwrap().unwrap();
        assert!(reader.next().await.is_none());

        assert!(matches!(parse_request(&l1), ParsedLine::Request(r) if r.method == "stop"));
        assert!(matches!(parse_request(&l2), ParsedLine::Request(r) if r.method == "set-bitrate"));
    }

    #[tokio::test]
    async fn oversized_line_is_a_framing_error() {
        // One line of (cap + 100) bytes with no newline → MaxLineLengthExceeded.
        let big = vec![b'x'; MAX_LINE_BYTES + 100];
        let mut reader = line_reader(&big[..]);
        let err = reader.next().await.unwrap().unwrap_err();
        assert!(matches!(err, LinesCodecError::MaxLineLengthExceeded));
    }

    #[test]
    fn malformed_json_is_recoverable() {
        assert!(matches!(
            parse_request("not json at all"),
            ParsedLine::Malformed(_)
        ));
        assert!(matches!(
            parse_request("{ broken"),
            ParsedLine::Malformed(_)
        ));
        // valid JSON but missing required jsonrpc/method → still malformed.
        assert!(matches!(
            parse_request(r#"{"id":1}"#),
            ParsedLine::Malformed(_)
        ));
        // wrong jsonrpc version → malformed.
        assert!(matches!(
            parse_request(r#"{"jsonrpc":"1.0","id":1,"method":"stop"}"#),
            ParsedLine::Malformed(_)
        ));
        assert!(matches!(parse_request(""), ParsedLine::Malformed(_)));
    }

    #[test]
    fn well_formed_request_parses() {
        let p = parse_request(
            r#"{"jsonrpc":"2.0","id":7,"method":"hello","params":{"protocol":"cerastream-ipc/1","client":"x"}}"#,
        );
        match p {
            ParsedLine::Request(r) => {
                assert_eq!(r.method, "hello");
                assert!(r.params.is_some());
            }
            ParsedLine::Malformed(e) => panic!("expected request, got malformed: {e}"),
        }
    }
}
