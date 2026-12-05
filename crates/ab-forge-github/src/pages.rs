//! The conditional page-chain fetcher used by the watcher (forge.md §6.2).
//!
//! Every page is requested with `If-None-Match` when cached. A `304` reuses
//! the cached body **and** its cached next link; a `200` without an `ETag`
//! invalidates the stale validator; an unrequested `304` is refetched once,
//! unconditionally. Shapes are validated before anything is cached, and a
//! chain longer than [`MAX_PAGES`] fails explicitly—callers never aggregate
//! a partial chain.

use ab_github::{
    CachedPage, EtagCache, GitHubApiError, GitHubClient, MAX_PAGES, RestOutcome, RestRequest,
};
use serde_json::Value;

/// Per-resource cap on URLs retained in the cache by failed or fenced
/// attempts. On overflow the resource's cached pages are evicted, so the
/// cache stays bounded however many failing attempts change their next links.
pub const RETAINED_URL_CAP: usize = 2 * MAX_PAGES;

/// The expected body of every page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    /// A JSON array (list endpoints).
    Array,
    /// An object whose named field is an array (`check_runs`, `statuses`).
    Object(&'static str),
    /// One JSON object; `Link` is ignored.
    Single,
}

/// A complete chain.
#[derive(Clone, Debug, PartialEq)]
pub struct Chain {
    /// All items across pages (for [`Shape::Single`], the one object).
    pub items: Vec<Value>,
    /// True only if every page was `304 Not Modified`.
    pub unchanged: bool,
    /// The absolute URL of every page, in order.
    pub urls: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PageError {
    Api(GitHubApiError),
    /// A page did not have the expected shape (`key` names the object field).
    Malformed {
        url_idx: usize,
        key: Option<&'static str>,
    },
    /// `limit` pages were fetched and the last still had a next link.
    PageCap {
        limit: usize,
    },
    /// The admission check failed (the binding or session was superseded).
    Fenced,
}

impl std::fmt::Display for PageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Api(e) => write!(f, "{e}"),
            Self::Malformed { url_idx, key } => match key {
                Some(k) => write!(f, "page {} has no `{k}` array", url_idx + 1),
                None => write!(f, "page {} has an unexpected shape", url_idx + 1),
            },
            Self::PageCap { limit } => {
                write!(f, "more than {limit} pages; refusing a partial result")
            }
            Self::Fenced => write!(f, "superseded"),
        }
    }
}

fn page_items(body: &Value, shape: Shape) -> Option<Vec<Value>> {
    match shape {
        Shape::Array => body.as_array().cloned(),
        Shape::Object(key) => body.get(key).and_then(Value::as_array).cloned(),
        Shape::Single => body.is_object().then(|| vec![body.clone()]),
    }
}

fn malformed(idx: usize, shape: Shape) -> PageError {
    PageError::Malformed {
        url_idx: idx,
        key: match shape {
            Shape::Object(k) => Some(k),
            _ => None,
        },
    }
}

/// Fetches the chain starting at `first` (an API path with query). `admit`
/// runs before every adapter-level request; every URL is pushed to `touched`
/// before it is sent, whatever the outcome.
pub fn fetch_chain(
    client: &GitHubClient,
    cache: &EtagCache,
    first: &str,
    shape: Shape,
    admit: &mut dyn FnMut() -> bool,
    touched: &mut Vec<String>,
) -> Result<Chain, PageError> {
    let mut url = format!("{}{}", client.api_base(), first);
    let mut chain = Chain {
        items: Vec::new(),
        unchanged: true,
        urls: Vec::new(),
    };
    let mut pages = 0usize;
    loop {
        if pages == MAX_PAGES {
            return Err(PageError::PageCap { limit: MAX_PAGES });
        }
        if !admit() {
            return Err(PageError::Fenced);
        }
        pages += 1;
        let idx = chain.urls.len();
        if !touched.contains(&url) {
            touched.push(url.clone());
        }
        let cached = cache.get(&url);
        let mut req = RestRequest::get(url.clone());
        if let Some(page) = &cached {
            req = req.if_none_match(page.etag.clone());
        }
        let outcome = client.rest(req).map_err(PageError::Api)?;
        let (body, next) = match (outcome, cached) {
            (RestOutcome::Modified(resp), _) => {
                chain.unchanged = false;
                store(cache, &url, resp, shape, idx)?
            }
            (RestOutcome::NotModified { .. }, Some(page)) => (page.body, page.link_next),
            (RestOutcome::NotModified { .. }, None) => {
                // A 304 we did not ask for: invalidate and refetch once.
                cache.remove(&url);
                if !admit() {
                    return Err(PageError::Fenced);
                }
                match client
                    .rest(RestRequest::get(url.clone()))
                    .map_err(PageError::Api)?
                {
                    RestOutcome::Modified(resp) => {
                        chain.unchanged = false;
                        store(cache, &url, resp, shape, idx)?
                    }
                    RestOutcome::NotModified { .. } => {
                        return Err(PageError::Api(GitHubApiError::Decode {
                            message:
                                "unexpected 304 Not Modified for an unconditional page request"
                                    .into(),
                        }));
                    }
                }
            }
        };
        let items = page_items(&body, shape).ok_or_else(|| {
            cache.remove(&url);
            malformed(idx, shape)
        })?;
        chain.items.extend(items);
        chain.urls.push(url.clone());
        match next {
            Some(next) if shape != Shape::Single => url = next,
            _ => return Ok(chain),
        }
    }
}

/// Validates a `200` page, then caches it (or invalidates the stale
/// validator when it carries no `ETag`).
fn store(
    cache: &EtagCache,
    url: &str,
    resp: ab_github::ApiResponse,
    shape: Shape,
    idx: usize,
) -> Result<(Value, Option<String>), PageError> {
    if page_items(&resp.body, shape).is_none() {
        cache.remove(url);
        return Err(malformed(idx, shape));
    }
    let next = if shape == Shape::Single {
        None
    } else {
        resp.link_next.clone()
    };
    match resp.etag {
        Some(etag) => cache.put(
            url,
            CachedPage {
                etag,
                body: resp.body.clone(),
                link_next: next.clone(),
            },
        ),
        None => {
            cache.remove(url);
        }
    }
    Ok((resp.body, next))
}

/// Settles one resource's URL ownership after an attempt.
///
/// - `Some(urls)` (success): every previously owned or touched URL not in
///   `urls` is pruned from the cache, and the resource owns exactly `urls`.
/// - `None` (failure or fence): the touched URLs join the owned set so they
///   stay reachable for later pruning. If that set exceeds `cap`, the
///   resource's cached pages are evicted and it owns nothing.
pub fn settle_owned(
    cache: &EtagCache,
    owned: &mut Vec<String>,
    touched: Vec<String>,
    result_urls: Option<&[String]>,
    cap: usize,
) {
    match result_urls {
        Some(urls) => {
            for u in owned.iter().chain(touched.iter()) {
                if !urls.contains(u) {
                    cache.remove(u);
                }
            }
            *owned = urls.to_vec();
        }
        None => {
            for u in touched {
                if !owned.contains(&u) {
                    owned.push(u);
                }
            }
            if owned.len() > cap {
                for u in owned.drain(..) {
                    cache.remove(&u);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
