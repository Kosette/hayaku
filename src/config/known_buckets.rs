/// Built-in official Scoop known buckets registry (matching Scoop's buckets.json).
pub const KNOWN_BUCKETS: &[(&str, &str)] = &[
    ("main", "https://github.com/ScoopInstaller/Main"),
    ("extras", "https://github.com/ScoopInstaller/Extras"),
    ("versions", "https://github.com/ScoopInstaller/Versions"),
    ("nirsoft", "https://github.com/ScoopInstaller/Nirsoft"),
    (
        "sysinternals",
        "https://github.com/niheaven/scoop-sysinternals",
    ),
    ("php", "https://github.com/ScoopInstaller/PHP"),
    (
        "nerd-fonts",
        "https://github.com/matthewjberger/scoop-nerd-fonts",
    ),
    (
        "nonportable",
        "https://github.com/ScoopInstaller/Nonportable",
    ),
    ("java", "https://github.com/ScoopInstaller/Java"),
    ("games", "https://github.com/Calinou/scoop-games"),
];

pub fn lookup_known_bucket(name: &str) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    KNOWN_BUCKETS
        .iter()
        .find(|(k, _)| *k == lower)
        .map(|(_, url)| *url)
}
