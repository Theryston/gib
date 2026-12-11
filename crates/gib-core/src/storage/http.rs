use std::io;

use reqwest::header::{CONTENT_RANGE, HeaderMap};
use reqwest::{Error, Response};

pub(super) async fn read_prefix(
    mut response: Response,
    limit: usize,
    map_error: fn(Error) -> io::Error,
) -> io::Result<Vec<u8>> {
    let mut prefix = Vec::new();
    while prefix.len() < limit {
        let Some(chunk) = response.chunk().await.map_err(map_error)? else {
            break;
        };
        let count = chunk.len().min(limit - prefix.len());
        prefix.extend_from_slice(&chunk[..count]);
    }
    Ok(prefix)
}

pub(super) fn matches_content_range(headers: &HeaderMap, first: u64, last: u64) -> bool {
    let mut values = headers.get_all(CONTENT_RANGE).iter();
    let Some(value) = values.next().and_then(|value| value.to_str().ok()) else {
        return false;
    };
    if values.next().is_some() {
        return false;
    }
    let Some((unit, range)) = value.split_once(' ') else {
        return false;
    };
    let Some((bounds, complete_length)) = range.split_once('/') else {
        return false;
    };
    let Some((start, end)) = bounds.split_once('-') else {
        return false;
    };
    unit.eq_ignore_ascii_case("bytes")
        && range_number(start) == Some(first)
        && range_number(end) == Some(last)
        && (complete_length == "*"
            || range_number(complete_length).is_some_and(|length| length > last))
}

fn range_number(number: &str) -> Option<u64> {
    number
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| number.parse().ok())
        .flatten()
}
