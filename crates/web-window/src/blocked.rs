//! Who only watches: v3 blocked the same. Where they can't be reached, pages
//! would wait for them.

/// With all below it, and only paths that begin so.
pub const BLOCKED: [(&str, &str); 15] = [
    ("google-analytics.com", ""),
    ("googletagmanager.com", ""),
    ("doubleclick.net", ""),
    ("googleapis.com", ""),
    ("www.google.com", "/ccm/collect"),
    ("www.google.com", "/pagead"),
    ("www.google.com", "/ads"),
    ("gstatic.com", "/firebasejs"),
    ("analytics.tiktok.com", ""),
    ("facebook.com", ""),
    ("facebook.net", ""),
    ("alb.reddit.com", ""),
    ("pixel-config.reddit.com", ""),
    ("conversions-config.reddit.com", ""),
    ("redditstatic.com", "/ads"),
];
