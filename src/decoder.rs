use bytes::{Bytes, BytesMut};
use eventsource_stream::{Event, EventStreamError, Eventsource};
use futures_core::Stream;
use futures_util::{pin_mut, stream, StreamExt};
use tokio_util::codec::Decoder as _;

/// Decode single ASCII data lines with russe. Delegate the rest of the response
/// to eventsource-stream when a frame needs its field or UTF-8 handling.
pub(crate) fn decode<E>(
    body: impl Stream<Item = Result<Bytes, E>>,
    last_event_id: String,
) -> impl Stream<Item = Result<Event, EventStreamError<E>>> {
    async_stream::try_stream! {
        pin_mut!(body);
        let mut decoder = russe::Decoder::default();
        let mut buffer = BytesMut::new();
        let mut scanned = 0;
        let mut started = false;

        'chunks: loop {
            let Some(chunk) = body.next().await else { return };
            let chunk = chunk.map_err(EventStreamError::Transport)?;
            buffer.extend_from_slice(&chunk);
            if !chunk.is_ascii() {
                break;
            }

            loop {
                let Some(pos) = memchr::memchr2(b'\r', b'\n', &buffer[scanned..]) else {
                    scanned = buffer.len();
                    continue 'chunks;
                };

                let end = scanned + pos;
                if buffer[end..] == *b"\n" {
                    scanned = end;
                    continue 'chunks;
                }

                if !buffer.starts_with(b"data:") || !buffer[end..].starts_with(b"\n\n") {
                    break 'chunks;
                }

                let mut frame = buffer.split_to(end + 2);
                let event = decoder.decode(&mut frame).expect("ASCII data is valid UTF-8");
                let Some(russe::Event::Message(message)) = event else {
                    unreachable!("a complete data line emits a message");
                };

                scanned = 0;
                started = true;
                yield Event {
                    event: "message".to_owned(),
                    data: message.data.into(),
                    id: String::new(),
                    retry: None,
                };
            }
        }

        // A blank line tells the fallback that a later BOM is inside the stream.
        let prefix = started.then(|| Bytes::from_static(b"\n"));
        let replay = prefix.into_iter().chain(Some(buffer.freeze())).map(Ok);
        let mut fallback = stream::iter(replay).chain(body).eventsource();
        fallback.set_last_event_id(last_event_id);
        pin_mut!(fallback);

        while let Some(event) = fallback.next().await {
            yield event?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_legacy_across_chunk_boundaries() {
        for wire in [
            &b"data: first\n\ndata:  second\n\ndata:\n\ndata: partial"[..],
            b"data: first\n\nid: 7\n\nretry: 500\n\ndata:\n\nevent: update\r\nid: 8\r\nretry: 20\r\ndata: caf\xc3\xa9\r\ndata: next\r\n\r\n",
            b"data: first\n\n\xef\xbb\xbfdata: skipped\n\n: ping\n\ndata: last\n\n",
            b"data: first\n\ndata: \xff\n\n",
        ] {
            for size in 1..=wire.len() {
                let chunks = || stream::iter(wire.chunks(size).map(|s| Ok::<_, ()>(Bytes::copy_from_slice(s))));
                let collect = |item: Result<Event, EventStreamError<()>>| item.map_err(|e| format!("{:?}", e));
                let expected = futures::executor::block_on(chunks().eventsource().map(collect).collect::<Vec<_>>());
                let actual = futures::executor::block_on(decode(chunks(), String::new()).map(collect).collect::<Vec<_>>());
                assert_eq!(actual, expected, "chunk size {}", size);
            }
        }
    }
}
