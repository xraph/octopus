//! Path matching utilities

use crate::route::Route;
use std::collections::HashMap;

/// Result of a successful route match
#[derive(Debug, Clone)]
pub struct Match {
    /// The matched route
    pub route: Route,

    /// Extracted path parameters
    pub params: HashMap<String, String>,

    /// Wildcard match (if any)
    pub wildcard: Option<String>,
}

/// One `/`-separated piece of a path pattern.
#[derive(Debug)]
enum Segment {
    /// A literal segment, matched exactly.
    Static(String),
    /// A `:name` parameter: one or more characters other than `/`.
    Param,
    /// A `*name` wildcard: any run of characters, `/` included.
    Wildcard,
}

/// Path pattern matcher
///
/// Dynamic patterns are matched segment by segment rather than with a
/// compiled regex. A Unicode `regex` for `/a/([^/]+)` costs tens of KiB once
/// built and far more while being built, and a gateway holding a couple of
/// thousand FARP routes paid for one per route.
#[derive(Debug)]
pub struct PathMatcher {
    /// Original pattern
    pattern: String,

    /// The pattern's non-empty segments (dynamic patterns only)
    segments: Vec<Segment>,

    /// Parameter names in order
    param_names: Vec<String>,

    /// Is this a static path (no params)?
    is_static: bool,

    /// Has wildcard (*)?
    has_wildcard: bool,
}

impl PathMatcher {
    /// Create a new path matcher from a pattern
    ///
    /// Patterns:
    /// - `/users` - static path
    /// - `/users/:id` - dynamic path with parameter
    /// - `/users/:id/posts/:post_id` - multiple parameters
    /// - `/static/*filepath` - wildcard (must be at end)
    pub fn new(pattern: impl Into<String>) -> Self {
        let pattern = pattern.into();
        let mut param_names = Vec::new();
        let mut has_wildcard = false;
        let mut is_static = true;

        // Check for parameters and wildcards
        for segment in pattern.split('/') {
            if let Some(param) = segment.strip_prefix(':') {
                is_static = false;
                param_names.push(param.to_string());
            } else if let Some(param) = segment.strip_prefix('*') {
                is_static = false;
                has_wildcard = true;
                param_names.push(param.to_string());
            }
        }

        // Empty segments are skipped, so `/a//b/` matches like `/a/b`.
        let segments = if is_static {
            Vec::new()
        } else {
            pattern
                .split('/')
                .filter(|segment| !segment.is_empty())
                .map(|segment| {
                    if segment.starts_with(':') {
                        Segment::Param
                    } else if segment.starts_with('*') {
                        Segment::Wildcard
                    } else {
                        Segment::Static(segment.to_string())
                    }
                })
                .collect()
        };

        Self {
            pattern,
            segments,
            param_names,
            is_static,
            has_wildcard,
        }
    }

    /// Match a path against this pattern
    pub fn matches(&self, path: &str) -> Option<HashMap<String, String>> {
        if self.is_static {
            // Fast path for static routes
            return (path == self.pattern).then(HashMap::new);
        }

        let mut captures = Vec::with_capacity(self.param_names.len());
        if !match_segments(&self.segments, path, &mut captures) {
            return None;
        }
        Some(
            self.param_names
                .iter()
                .cloned()
                .zip(captures.into_iter().map(str::to_string))
                .collect(),
        )
    }

    /// Get the pattern
    pub fn pattern(&self) -> &str {
        &self.pattern
    }

    /// Is this a static path?
    pub fn is_static(&self) -> bool {
        self.is_static
    }

    /// Has wildcard?
    pub fn has_wildcard(&self) -> bool {
        self.has_wildcard
    }

    /// Get parameter names
    pub fn param_names(&self) -> &[String] {
        &self.param_names
    }
}

/// Match `path` against `segments`, each preceded by a `/`, with nothing
/// left over, pushing every parameter and wildcard capture in order. This is
/// the match the pattern `^/seg/([^/]+)/(.*)$` would make: a parameter runs up
/// to the next `/`, and a wildcard is greedy, gives back as little as the
/// segments after it need, and (like `.`) never crosses a newline.
fn match_segments<'p>(segments: &[Segment], path: &'p str, captures: &mut Vec<&'p str>) -> bool {
    let Some((segment, rest_segments)) = segments.split_first() else {
        return path.is_empty();
    };
    let Some(rest) = path.strip_prefix('/') else {
        return false;
    };
    match segment {
        Segment::Static(literal) => rest
            .strip_prefix(literal.as_str())
            .is_some_and(|rest| match_segments(rest_segments, rest, captures)),
        Segment::Param => {
            let len = rest.find('/').unwrap_or(rest.len());
            let (value, rest) = rest.split_at(len);
            if value.is_empty() {
                return false;
            }
            captures.push(value);
            if match_segments(rest_segments, rest, captures) {
                return true;
            }
            captures.pop();
            false
        }
        Segment::Wildcard => {
            let limit = rest.find('\n').unwrap_or(rest.len());
            if rest_segments.is_empty() {
                // The common case, a trailing wildcard, takes the rest.
                if limit != rest.len() {
                    return false;
                }
                captures.push(rest);
                return true;
            }
            for end in (0..=limit).rev().filter(|&end| rest.is_char_boundary(end)) {
                let (value, tail) = rest.split_at(end);
                captures.push(value);
                if match_segments(rest_segments, tail, captures) {
                    return true;
                }
                captures.pop();
            }
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_static_path() {
        let matcher = PathMatcher::new("/users");
        assert!(matcher.is_static());
        assert!(!matcher.has_wildcard());

        assert!(matcher.matches("/users").is_some());
        assert!(matcher.matches("/users/123").is_none());
    }

    #[test]
    fn test_single_param() {
        let matcher = PathMatcher::new("/users/:id");
        assert!(!matcher.is_static());
        assert_eq!(matcher.param_names(), &["id"]);

        let params = matcher.matches("/users/123").unwrap();
        assert_eq!(params.get("id"), Some(&"123".to_string()));

        assert!(matcher.matches("/users").is_none());
    }

    #[test]
    fn test_multiple_params() {
        let matcher = PathMatcher::new("/users/:user_id/posts/:post_id");
        assert_eq!(matcher.param_names(), &["user_id", "post_id"]);

        let params = matcher.matches("/users/42/posts/100").unwrap();
        assert_eq!(params.get("user_id"), Some(&"42".to_string()));
        assert_eq!(params.get("post_id"), Some(&"100".to_string()));
    }

    #[test]
    fn test_wildcard() {
        let matcher = PathMatcher::new("/static/*filepath");
        assert!(matcher.has_wildcard());
        assert_eq!(matcher.param_names(), &["filepath"]);

        let params = matcher.matches("/static/css/main.css").unwrap();
        assert_eq!(params.get("filepath"), Some(&"css/main.css".to_string()));
    }

    #[test]
    fn test_complex_pattern() {
        let matcher = PathMatcher::new("/api/v1/users/:id/documents/:doc_id");

        let params = matcher
            .matches("/api/v1/users/alice/documents/report")
            .unwrap();
        assert_eq!(params.get("id"), Some(&"alice".to_string()));
        assert_eq!(params.get("doc_id"), Some(&"report".to_string()));

        assert!(matcher
            .matches("/api/v2/users/alice/documents/report")
            .is_none());
    }

    #[test]
    fn test_no_match() {
        let matcher = PathMatcher::new("/users/:id");

        assert!(matcher.matches("/posts/123").is_none());
        assert!(matcher.matches("/users").is_none());
        assert!(matcher.matches("/users/123/extra").is_none());
    }

    /// The regex `PathMatcher` used to build, kept here as the reference
    /// the segment matcher must agree with.
    fn regex_matches(pattern: &str, path: &str) -> Option<HashMap<String, String>> {
        let mut regex_str = String::from("^");
        let mut names = Vec::new();
        for segment in pattern.split('/').filter(|s| !s.is_empty()) {
            regex_str.push('/');
            if let Some(name) = segment.strip_prefix(':') {
                regex_str.push_str("([^/]+)");
                names.push(name.to_string());
            } else if let Some(name) = segment.strip_prefix('*') {
                regex_str.push_str("(.*)");
                names.push(name.to_string());
            } else {
                regex_str.push_str(&regex::escape(segment));
            }
        }
        regex_str.push('$');
        let captures = regex::Regex::new(&regex_str).unwrap().captures(path)?;
        Some(
            names
                .into_iter()
                .enumerate()
                .filter_map(|(i, name)| Some((name, captures.get(i + 1)?.as_str().to_string())))
                .collect(),
        )
    }

    #[test]
    fn test_matches_like_the_regex_it_replaced() {
        let patterns = [
            "/users/:id",
            "/users/:id/",
            "//users//:id",
            "/users/:id/posts/:post_id",
            "/static/*filepath",
            "/static/*",
            "/*all",
            "/a/*rest/b",
            "/a/*rest/:id",
            "/a/*x/*y",
            "/a.b/:id",
            "/a+b(c)/:id",
            "/münchen/:straße",
            "/:a/:b/:c",
        ];
        let paths = [
            "",
            "/",
            "/users",
            "/users/",
            "/users/42",
            "/users/42/",
            "/users//42",
            "/users/42/posts/7",
            "/users/42/posts/",
            "/static",
            "/static/",
            "/static/css/main.css",
            "/a/b",
            "/a//b",
            "/a/x/b",
            "/a/x/y/b",
            "/a/x/b/b",
            "/a/x/b/c",
            "/a/x/y",
            "/axb/1",
            "/a.b/1",
            "/a+b(c)/1",
            "/münchen/hauptstraße",
            "/münchen/",
            "/x/y/z",
            "/x/y/z/",
            "/x/y\nz/w",
            "/static/a\nb",
            "/a/x\n/b",
        ];
        for pattern in patterns {
            let matcher = PathMatcher::new(pattern);
            for path in paths {
                assert_eq!(
                    matcher.matches(path),
                    regex_matches(pattern, path),
                    "pattern {pattern:?} path {path:?}"
                );
            }
        }
    }
}
