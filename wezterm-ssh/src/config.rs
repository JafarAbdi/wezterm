//! Parse an ssh_config(5) formatted config file
use regex::{Captures, Regex};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub type ConfigMap = BTreeMap<String, String>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSshRoute {
    jumps: Vec<ConfigMap>,
    target: ConfigMap,
}

impl ResolvedSshRoute {
    pub fn direct(target: ConfigMap) -> Self {
        Self {
            jumps: Vec::new(),
            target,
        }
    }

    pub fn new(jumps: Vec<ConfigMap>, target: ConfigMap) -> Self {
        Self { jumps, target }
    }

    pub(crate) fn into_parts(self) -> (Vec<ConfigMap>, ConfigMap) {
        (self.jumps, self.target)
    }

    pub fn jumps(&self) -> &[ConfigMap] {
        &self.jumps
    }

    pub fn target(&self) -> &ConfigMap {
        &self.target
    }
}

fn option_is_set(options: &ConfigMap, key: &str) -> bool {
    if matches!(key, "proxycommand" | "proxyjump") {
        options.contains_key("proxycommand") || options.contains_key("proxyjump")
    } else {
        options.contains_key(key)
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ProxyJumpSpec {
    user: Option<String>,
    host: String,
    port: Option<u16>,
}

fn parse_proxy_jump(value: &str) -> anyhow::Result<Vec<ProxyJumpSpec>> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("none") {
        return Ok(vec![]);
    }
    if value.is_empty() {
        anyhow::bail!("ProxyJump cannot be empty");
    }

    value
        .split(',')
        .map(|spec| {
            let spec = spec.trim();
            if spec.is_empty() || spec.chars().any(char::is_whitespace) {
                anyhow::bail!("invalid ProxyJump destination `{spec}`");
            }

            let (user, destination) = match spec.rsplit_once('@') {
                Some(("", _)) | Some((_, "")) => {
                    anyhow::bail!("invalid ProxyJump destination `{spec}`");
                }
                Some((user, destination)) => (Some(user.to_string()), destination),
                None => (None, spec),
            };

            let (host, port) = if let Some(destination) = destination.strip_prefix('[') {
                let Some((host, suffix)) = destination.split_once(']') else {
                    anyhow::bail!("invalid ProxyJump destination `{spec}`");
                };
                let port = match suffix.strip_prefix(':') {
                    Some(port) => Some(parse_proxy_jump_port(port, spec)?),
                    None if suffix.is_empty() => None,
                    None => anyhow::bail!("invalid ProxyJump destination `{spec}`"),
                };
                (host, port)
            } else if destination.matches(':').count() == 1 {
                let (host, port) = destination.split_once(':').unwrap();
                (host, Some(parse_proxy_jump_port(port, spec)?))
            } else {
                (destination, None)
            };

            if host.is_empty() {
                anyhow::bail!("invalid ProxyJump destination `{spec}`");
            }

            Ok(ProxyJumpSpec {
                user,
                host: host.to_string(),
                port,
            })
        })
        .collect()
}

fn parse_proxy_jump_port(port: &str, spec: &str) -> anyhow::Result<u16> {
    match port.parse::<u16>() {
        Ok(port) if port != 0 => Ok(port),
        _ => anyhow::bail!("invalid port in ProxyJump destination `{spec}`"),
    }
}

/// A Pattern in a `Host` list
#[derive(Debug, PartialEq, Eq, Clone)]
struct Pattern {
    negated: bool,
    pattern: String,
    original: String,
    is_literal: bool,
}

/// Compile a glob style pattern string into a regex pattern string
fn wildcard_to_pattern(s: &str) -> (String, bool) {
    let mut pattern = String::new();
    let mut is_literal = true;
    pattern.push('^');
    for c in s.chars() {
        if c == '*' {
            pattern.push_str(".*");
            is_literal = false;
        } else if c == '?' {
            pattern.push('.');
            is_literal = false;
        } else {
            let s = regex::escape(&c.to_string());
            pattern.push_str(&s);
        }
    }
    pattern.push('$');
    (pattern, is_literal)
}

impl Pattern {
    /// Returns true if this pattern matches the provided hostname
    fn match_text(&self, hostname: &str) -> bool {
        if let Ok(re) = Regex::new(&self.pattern) {
            re.is_match(hostname)
        } else {
            false
        }
    }

    fn new(text: &str, negated: bool) -> Self {
        let (pattern, is_literal) = wildcard_to_pattern(text);
        Self {
            pattern,
            is_literal,
            negated,
            original: text.to_string(),
        }
    }

    /// Returns true if hostname matches the
    /// condition specified by a list of patterns
    fn match_group(hostname: &str, patterns: &[Self]) -> bool {
        for pat in patterns {
            if pat.match_text(hostname) {
                // We got a definitive name match.
                // If it was an exlusion then we've been told
                // that this doesn't really match, otherwise
                // we got one that we were looking for
                return !pat.negated;
            }
        }
        false
    }
}

#[derive(Clone, Eq, PartialEq, Debug)]
enum Criteria {
    Host(Vec<Pattern>),
    Exec(String),
    OriginalHost(Vec<Pattern>),
    User(Vec<Pattern>),
    LocalUser(Vec<Pattern>),
    All,
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
enum Context {
    FirstPass,
    Canonical,
    Final,
}

/// Represents `Host pattern,list` stanza in the config,
/// and the options that it logically contains
#[derive(Debug, PartialEq, Eq, Clone)]
struct MatchGroup {
    criteria: Vec<Criteria>,
    context: Context,
    options: ConfigMap,
}

impl MatchGroup {
    fn is_match(&self, hostname: &str, user: &str, local_user: &str, context: Context) -> bool {
        if self.context != context {
            return false;
        }
        for c in &self.criteria {
            match c {
                Criteria::Host(patterns) => {
                    if !Pattern::match_group(hostname, patterns) {
                        return false;
                    }
                }
                Criteria::Exec(_) => {
                    log::warn!("Match Exec is not implemented");
                }
                Criteria::OriginalHost(patterns) => {
                    if !Pattern::match_group(hostname, patterns) {
                        return false;
                    }
                }
                Criteria::User(patterns) => {
                    if !Pattern::match_group(user, patterns) {
                        return false;
                    }
                }
                Criteria::LocalUser(patterns) => {
                    if !Pattern::match_group(local_user, patterns) {
                        return false;
                    }
                }
                Criteria::All => {
                    // Always matches
                }
            }
        }
        true
    }
}

/// Holds the ordered set of parsed options.
/// The config file semantics are that the first matching value
/// for a given option takes precedence
#[derive(Debug, PartialEq, Eq, Clone)]
struct ParsedConfigFile {
    /// options that appeared before any `Host` stanza
    options: ConfigMap,
    /// options inside a `Host` stanza
    groups: Vec<MatchGroup>,
    /// list of loaded file names
    loaded_files: Vec<PathBuf>,
}

impl ParsedConfigFile {
    fn parse(s: &str, cwd: Option<&Path>, source_file: Option<&Path>) -> Self {
        let mut options = ConfigMap::new();
        let mut groups = vec![];
        let mut loaded_files = vec![];

        if let Some(source) = source_file {
            loaded_files.push(source.to_path_buf());
        }

        Self::parse_impl(s, cwd, &mut options, &mut groups, &mut loaded_files);

        Self {
            options,
            groups,
            loaded_files,
        }
    }

    fn do_include(
        pattern: &str,
        cwd: Option<&Path>,
        options: &mut ConfigMap,
        groups: &mut Vec<MatchGroup>,
        loaded_files: &mut Vec<PathBuf>,
    ) {
        match filenamegen::Glob::new(&pattern) {
            Ok(g) => {
                match cwd
                    .as_ref()
                    .map(|p| p.to_path_buf())
                    .or_else(|| std::env::current_dir().ok())
                {
                    Some(cwd) => {
                        for path in g.walk(&cwd) {
                            let path = if path.is_absolute() {
                                path
                            } else {
                                cwd.join(path)
                            };
                            match std::fs::read_to_string(&path) {
                                Ok(data) => {
                                    loaded_files.push(path.clone());
                                    Self::parse_impl(
                                        &data,
                                        Some(&cwd),
                                        options,
                                        groups,
                                        loaded_files,
                                    );
                                }
                                Err(err) => {
                                    log::error!(
                                        "error expanding `Include {}`: unable to open {}: {:#}",
                                        pattern,
                                        path.display(),
                                        err
                                    );
                                }
                            }
                        }
                    }
                    None => {
                        log::error!(
                            "error expanding `Include {}`: unable to determine cwd",
                            pattern
                        );
                    }
                }
            }
            Err(err) => {
                log::error!("error expanding `Include {}`: {:#}", pattern, err);
            }
        }
    }

    fn parse_impl(
        s: &str,
        cwd: Option<&Path>,
        options: &mut ConfigMap,
        groups: &mut Vec<MatchGroup>,
        loaded_files: &mut Vec<PathBuf>,
    ) {
        for line in s.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            if let Some(sep) = line.find(|c: char| c == '=' || c.is_whitespace()) {
                let (k, v) = line.split_at(sep);
                let k = k.trim().to_lowercase();
                let v = v[1..].trim();

                let v = if v.starts_with('"') && v.ends_with('"') {
                    &v[1..v.len() - 1]
                } else {
                    v
                };

                fn parse_pattern_list(v: &str) -> Vec<Pattern> {
                    let mut patterns = vec![];
                    for p in v.split(',') {
                        let p = p.trim();
                        if p.starts_with('!') {
                            patterns.push(Pattern::new(&p[1..], true));
                        } else {
                            patterns.push(Pattern::new(p, false));
                        }
                    }
                    patterns
                }
                fn parse_whitespace_pattern_list(v: &str) -> Vec<Pattern> {
                    let mut patterns = vec![];
                    for p in v.split_ascii_whitespace() {
                        let p = p.trim();
                        if p.starts_with('!') {
                            patterns.push(Pattern::new(&p[1..], true));
                        } else {
                            patterns.push(Pattern::new(p, false));
                        }
                    }
                    patterns
                }

                if k == "include" {
                    Self::do_include(v, cwd, options, groups, loaded_files);
                    continue;
                }

                if k == "host" {
                    let patterns = parse_whitespace_pattern_list(v);
                    groups.push(MatchGroup {
                        criteria: vec![Criteria::Host(patterns)],
                        options: ConfigMap::new(),
                        context: Context::FirstPass,
                    });
                    continue;
                }

                if k == "match" {
                    let mut criteria = vec![];
                    let mut context = Context::FirstPass;

                    let mut tokens = v.split_ascii_whitespace();

                    while let Some(cname) = tokens.next() {
                        match cname.to_ascii_lowercase().as_str() {
                            "all" => {
                                criteria.push(Criteria::All);
                            }
                            "canonical" => {
                                context = Context::Canonical;
                            }
                            "final" => {
                                context = Context::Final;
                            }
                            "exec" => {
                                criteria.push(Criteria::Exec(
                                    tokens.next().unwrap_or("false").to_string(),
                                ));
                            }
                            "host" => {
                                criteria.push(Criteria::Host(parse_pattern_list(
                                    tokens.next().unwrap_or(""),
                                )));
                            }
                            "originalhost" => {
                                criteria.push(Criteria::OriginalHost(parse_pattern_list(
                                    tokens.next().unwrap_or(""),
                                )));
                            }
                            "user" => {
                                criteria.push(Criteria::User(parse_pattern_list(
                                    tokens.next().unwrap_or(""),
                                )));
                            }
                            "localuser" => {
                                criteria.push(Criteria::LocalUser(parse_pattern_list(
                                    tokens.next().unwrap_or(""),
                                )));
                            }
                            _ => break,
                        }
                    }

                    groups.push(MatchGroup {
                        criteria,
                        options: ConfigMap::new(),
                        context,
                    });
                    continue;
                }

                fn add_option(options: &mut ConfigMap, k: String, v: &str) {
                    // first option wins in ssh_config, except for identityfile
                    // which explicitly allows multiple entries to combine together
                    let is_identity_file = k == "identityfile";
                    if !is_identity_file && option_is_set(options, &k) {
                        return;
                    }
                    options
                        .entry(k)
                        .and_modify(|e| {
                            e.push(' ');
                            e.push_str(v);
                        })
                        .or_insert_with(|| v.to_string());
                }

                if let Some(group) = groups.last_mut() {
                    add_option(&mut group.options, k, v);
                } else {
                    add_option(options, k, v);
                }
            }
        }
    }

    /// Apply configuration values that match the specified hostname to target,
    /// but only if a given key is not already present in target, because the
    /// semantics are that the first match wins
    fn apply_matches(
        &self,
        hostname: &str,
        user: &str,
        local_user: &str,
        context: Context,
        target: &mut ConfigMap,
    ) -> bool {
        let mut needs_reparse = false;

        for (k, v) in &self.options {
            if !option_is_set(target, k) {
                target.insert(k.to_string(), v.to_string());
            }
        }
        for group in &self.groups {
            if group.context != Context::FirstPass {
                needs_reparse = true;
            }
            if group.is_match(hostname, user, local_user, context) {
                for (k, v) in &group.options {
                    if !option_is_set(target, k) {
                        target.insert(k.to_string(), v.to_string());
                    }
                }
            }
        }

        needs_reparse
    }
}

/// A context for resolving configuration values.
/// Holds a combination of environment and token expansion state,
/// as well as the set of configs that should be consulted.
#[derive(Debug, Clone)]
pub struct Config {
    config_files: Vec<ParsedConfigFile>,
    options: ConfigMap,
    tokens: ConfigMap,
    environment: Option<ConfigMap>,
}

impl Config {
    /// Create a new context without any config files loaded
    pub fn new() -> Self {
        Self {
            config_files: vec![],
            options: ConfigMap::new(),
            tokens: ConfigMap::new(),
            environment: None,
        }
    }

    /// Assign a fake environment map, useful for testing.
    /// The environment is used to expand certain values
    /// from the config.
    pub fn assign_environment(&mut self, env: ConfigMap) {
        self.environment.replace(env);
    }

    /// Assigns token names and expansions for use with a number of
    /// options.  The names and expansions are specified
    /// by `man 5 ssh_config`
    pub fn assign_tokens(&mut self, tokens: ConfigMap) {
        self.tokens = tokens;
    }

    /// Assign the value for an option.
    /// This is logically equivalent to the user specifying command
    /// line options to override config values.
    /// These values take precedence over any values found in config files.
    pub fn set_option<K: AsRef<str>, V: AsRef<str>>(&mut self, key: K, value: V) {
        let key = key.as_ref().to_lowercase();
        if matches!(key.as_str(), "proxycommand" | "proxyjump")
            && !self.options.contains_key(&key)
            && option_is_set(&self.options, &key)
        {
            return;
        }
        self.options.insert(key, value.as_ref().to_string());
    }

    /// Parse `config_string` as if it were the contents of an `ssh_config` file,
    /// and add that to the list of configs.
    pub fn add_config_string(&mut self, config_string: &str) {
        self.config_files
            .push(ParsedConfigFile::parse(config_string, None, None));
    }

    /// Open `path`, read its contents and parse it as an `ssh_config` file,
    /// adding that to the list of configs
    pub fn add_config_file<P: AsRef<Path>>(&mut self, path: P) {
        if let Ok(data) = std::fs::read_to_string(path.as_ref()) {
            self.config_files.push(ParsedConfigFile::parse(
                &data,
                path.as_ref().parent(),
                Some(path.as_ref()),
            ));
        }
    }

    /// Convenience method for adding the ~/.ssh/config and system-wide
    /// `/etc/ssh/config` files to the list of configs
    pub fn add_default_config_files(&mut self) {
        // An Android app has no user or system ssh configuration; every
        // option comes from the profile the app validated.
        if cfg!(target_os = "android") {
            return;
        }
        if let Some(home) = dirs_next::home_dir() {
            self.add_config_file(home.join(".ssh").join("config"));
        }
        self.add_config_file("/etc/ssh/ssh_config");
        if let Ok(sysdrive) = std::env::var("SystemDrive") {
            self.add_config_file(format!("{}/ProgramData/ssh/ssh_config", sysdrive));
        }
    }

    fn resolve_local_host(&self, include_domain_name: bool) -> String {
        let hostname = if cfg!(test) {
            // Use a fixed and plausible name for the local hostname
            // when running tests.  This isn't an ideal solution, but
            // it is convenient and sufficient at the time of writing
            "localhost".to_string()
        } else {
            gethostname::gethostname().to_string_lossy().to_string()
        };

        if include_domain_name {
            hostname
        } else {
            match hostname.split_once('.') {
                Some((hostname, _domain)) => hostname.to_string(),
                None => hostname,
            }
        }
    }

    fn resolve_local_user(&self) -> String {
        for user in &["USER", "USERNAME"] {
            if let Some(user) = self.resolve_env(user) {
                return user;
            }
        }
        "unknown-user".to_string()
    }

    /// Resolve the configuration for a given host.
    /// The returned map will expand environment and tokens for options
    /// where that is specified.
    /// Note that in some configurations, the config should be parsed once
    /// to resolve the main configuration, and then based on some options
    /// (such as CanonicalHostname), the tokens should be updated and
    /// the config parsed a second time in order for value expansion
    /// to have the same results as `ssh`.
    pub fn for_host<H: AsRef<str>>(&self, host: H) -> ConfigMap {
        let host = host.as_ref();
        let local_user = self.resolve_local_user();
        let target_user = &local_user;

        let mut result = self.options.clone();
        let mut needs_reparse = false;

        for config in &self.config_files {
            if config.apply_matches(
                host,
                target_user,
                &local_user,
                Context::FirstPass,
                &mut result,
            ) {
                needs_reparse = true;
            }
        }

        if needs_reparse {
            log::debug!(
                "ssh configuration uses options that require two-phase \
                parsing, which isn't supported"
            );
        }

        let mut token_map = self.tokens.clone();
        token_map.insert("%h".to_string(), host.to_string());
        result
            .entry("hostname".to_string())
            .and_modify(|curr| {
                if let Some(tokens) = self.should_expand_tokens("hostname") {
                    self.expand_tokens(curr, tokens, &token_map);
                }
            })
            .or_insert_with(|| host.to_string());
        token_map.insert("%h".to_string(), result["hostname"].to_string());
        token_map.insert("%n".to_string(), host.to_string());
        token_map.insert("%r".to_string(), target_user.to_string());
        let port = result
            .entry("port".to_string())
            .or_insert_with(|| "22".to_string());
        token_map.insert("%p".to_string(), port.clone());
        if let Some(jump) = result.get_mut("proxyjump") {
            if let Some(tokens) = self.should_expand_tokens("proxyjump") {
                self.expand_tokens(jump, tokens, &token_map);
            }
        }
        token_map.insert(
            "%j".to_string(),
            result
                .get("proxyjump")
                .filter(|value| !value.eq_ignore_ascii_case("none"))
                .cloned()
                .unwrap_or_default(),
        );

        for (k, v) in &mut result {
            if k == "proxyjump" {
                continue;
            }
            if let Some(tokens) = self.should_expand_tokens(k) {
                self.expand_tokens(v, tokens, &token_map);
            }

            if self.should_expand_environment(k) {
                self.expand_environment(v);
            }
        }

        result
            .entry("user".to_string())
            .or_insert_with(|| target_user.clone());

        if !result.contains_key("userknownhostsfile") {
            if let Some(home) = self.resolve_home() {
                result.insert(
                    "userknownhostsfile".to_string(),
                    format!("{}/.ssh/known_hosts {}/.ssh/known_hosts2", home, home,),
                );
            }
        }

        if !result.contains_key("identityfile") {
            if let Some(home) = self.resolve_home() {
                result.insert(
                    "identityfile".to_string(),
                    format!(
                        "{}/.ssh/id_dsa {}/.ssh/id_ecdsa {}/.ssh/id_ed25519 {}/.ssh/id_rsa",
                        home, home, home, home
                    ),
                );
            }
        }

        if !result.contains_key("identityagent") {
            if let Some(sock_path) = self.resolve_env("SSH_AUTH_SOCK") {
                result.insert("identityagent".to_string(), sock_path);
            }
        }

        result
    }

    /// Resolve the effective ProxyJump chain for a host configuration.
    /// Explicit users and ports in ProxyJump override values from jump aliases.
    ///
    /// As in OpenSSH, which runs `ProxyJump a,b` as `ssh -J a -W %h:%p b`,
    /// the first jump's own ProxyJump is chained before it, while each later
    /// jump is reached through the preceding one, so its own
    /// ProxyJump/ProxyCommand do not apply.  Only the first hop of the
    /// returned route keeps a ProxyCommand; no hop keeps a ProxyJump.
    pub fn resolve_proxy_jump(&self, host_config: &ConfigMap) -> anyhow::Result<Vec<ConfigMap>> {
        let mut route = vec![];
        self.resolve_proxy_jump_into(host_config, &mut vec![], &mut route)?;
        for (idx, hop) in route.iter_mut().enumerate() {
            hop.remove("proxyjump");
            if idx > 0 {
                hop.remove("proxycommand");
            }
        }
        Ok(route)
    }

    fn resolve_proxy_jump_into(
        &self,
        host_config: &ConfigMap,
        resolving: &mut Vec<String>,
        route: &mut Vec<ConfigMap>,
    ) -> anyhow::Result<()> {
        let Some(proxy_jump) = host_config.get("proxyjump") else {
            return Ok(());
        };

        for (idx, jump) in parse_proxy_jump(proxy_jump)?.into_iter().enumerate() {
            let mut config = self.for_host(&jump.host);
            if let Some(user) = jump.user {
                config.insert("user".to_string(), user);
            }
            if let Some(port) = jump.port {
                config.insert("port".to_string(), port.to_string());
            }
            if idx == 0 {
                if resolving.contains(&jump.host) {
                    anyhow::bail!(
                        "ProxyJump cycle: {} -> {}",
                        resolving.join(" -> "),
                        jump.host
                    );
                }
                resolving.push(jump.host);
                self.resolve_proxy_jump_into(&config, resolving, route)?;
                resolving.pop();
            }
            route.push(config);
        }
        Ok(())
    }

    pub fn resolve_route(&self, target: ConfigMap) -> anyhow::Result<ResolvedSshRoute> {
        let jumps = self.resolve_proxy_jump(&target)?;
        Ok(ResolvedSshRoute::new(jumps, target))
    }

    /// Return true if a given option name is subject to environment variable
    /// expansion.
    fn should_expand_environment(&self, key: &str) -> bool {
        match key {
            "certificatefile" | "controlpath" | "identityagent" | "identityfile"
            | "userknownhostsfile" | "localforward" | "remoteforward" => true,
            _ => false,
        }
    }

    /// Returns a set of tokens that should be expanded for a given option name
    fn should_expand_tokens(&self, key: &str) -> Option<&[&str]> {
        match key {
            "certificatefile" | "controlpath" | "identityagent" | "identityfile"
            | "localforward" | "remotecommand" | "remoteforward" | "userknownkostsfile" => Some(&[
                "%C", "%d", "%h", "%i", "%j", "%L", "%l", "%n", "%p", "%r", "%u",
            ]),
            "hostname" => Some(&["%h"]),
            "localcommand" => Some(&[
                "%C", "%d", "%h", "%i", "%j", "%k", "%L", "%l", "%n", "%p", "%r", "%T", "%u",
            ]),
            "proxycommand" | "proxyjump" => Some(&["%h", "%n", "%p", "%r"]),
            _ => None,
        }
    }

    /// Resolve the home directory.
    /// For the sake of unit testing, this will look for HOME in the provided
    /// environment override before asking the system for the home directory.
    fn resolve_home(&self) -> Option<String> {
        if let Some(env) = self.environment.as_ref() {
            if let Some(home) = env.get("HOME") {
                return Some(home.to_string());
            }
        }
        if let Some(home) = dirs_next::home_dir() {
            if let Some(home) = home.to_str() {
                return Some(home.to_string());
            }
        }
        None
    }

    fn resolve_uid(&self) -> String {
        #[cfg(test)]
        if let Some(env) = self.environment.as_ref() {
            // For testing purposes only, allow pretending that we
            // have a specific fixed UID so that test expectations
            // are easier to handle with snapshots
            if let Some(uid) = env.get("WEZTERM_SSH_UID") {
                return uid.to_string();
            }
        }

        #[cfg(unix)]
        {
            let uid = unsafe { libc::getuid() };
            return uid.to_string();
        }

        #[cfg(not(unix))]
        {
            String::new()
        }
    }

    /// Perform token substitution
    fn expand_tokens(&self, value: &mut String, tokens: &[&str], token_map: &ConfigMap) {
        let orig_value = value.to_string();
        for &t in tokens {
            if let Some(v) = token_map.get(t) {
                *value = value.replace(t, v);
            } else if t == "%i" {
                *value = value.replace(t, &self.resolve_uid());
            } else if t == "%u" {
                *value = value.replace(t, &self.resolve_local_user());
            } else if t == "%l" {
                *value = value.replace(t, &self.resolve_local_host(false));
            } else if t == "%L" {
                *value = value.replace(t, &self.resolve_local_host(true));
            } else if t == "%d" {
                if let Some(home) = self.resolve_home() {
                    let mut items = value
                        .split_whitespace()
                        .map(|s| s.to_string())
                        .collect::<Vec<String>>();
                    for item in &mut items {
                        if item.starts_with("~/") {
                            item.replace_range(0..1, &home);
                        } else {
                            *item = item.replace(t, &home);
                        }
                    }
                    *value = items.join(" ");
                }
            } else if t == "%T" {
                // %T: The local tun(4) or tap(4) network interface assigned if tunnel
                // forwarding was requested, or "NONE" otherwise.
                // We don't support this function, so it is always NONE
                *value = value.replace(t, "NONE");
            } else if t == "%C" && value.contains("%C") {
                // %C: Hash of %l%h%p%r%j
                use sha2::Digest;
                let mut c_value = "%l%h%p%r%j".to_string();
                self.expand_tokens(&mut c_value, tokens, token_map);
                let hashed = hex::encode(sha2::Sha256::digest(&c_value.as_bytes()));
                *value = value.replace("%C", &hashed);
            } else if value.contains(t) {
                log::warn!("Unsupported token {t} when evaluating `{orig_value}`");
            }
        }

        *value = value.replace("%%", "%");
    }

    /// Resolve an environment variable; if an override is set use that,
    /// otherwise read from the real environment.
    fn resolve_env(&self, name: &str) -> Option<String> {
        if let Some(env) = self.environment.as_ref() {
            env.get(name).cloned()
        } else {
            std::env::var(name).ok()
        }
    }

    /// Look for `${NAME}` and substitute the value of the `NAME` env var
    /// into the provided string.
    fn expand_environment(&self, value: &mut String) {
        let re = Regex::new(r#"\$\{([a-zA-Z_][a-zA-Z_0-9]+)\}"#).unwrap();
        *value = re
            .replace_all(value, |caps: &Captures| -> String {
                if let Some(rep) = self.resolve_env(&caps[1]) {
                    rep
                } else {
                    caps[0].to_string()
                }
            })
            .to_string();
    }

    /// Returns the list of file names that were loaded as part of parsing
    /// the ssh config
    pub fn loaded_config_files(&self) -> Vec<PathBuf> {
        let mut files = vec![];

        for config in &self.config_files {
            for file in &config.loaded_files {
                if !files.contains(file) {
                    files.push(file.to_path_buf());
                }
            }
        }

        files
    }

    /// Returns the list of host names that have defined ssh config entries.
    /// The host names are literal (non-pattern), non-negated hosts extracted
    /// from `Host` and `Match` stanzas in the ssh config.
    pub fn enumerate_hosts(&self) -> Vec<String> {
        let mut hosts = vec![];

        for config in &self.config_files {
            for group in &config.groups {
                for c in &group.criteria {
                    if let Criteria::Host(patterns) = c {
                        for pattern in patterns {
                            if pattern.is_literal && !pattern.negated {
                                if !hosts.contains(&pattern.original) {
                                    hosts.push(pattern.original.clone());
                                }
                            }
                        }
                    }
                }
            }
        }

        hosts
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use k9::snapshot;

    #[test]
    fn parse_keepalive() {
        let mut config = Config::new();
        config.add_config_string(
            r#"
        Host foo
            ServerAliveInterval 60
            "#,
        );
        let mut fake_env = ConfigMap::new();
        fake_env.insert("HOME".to_string(), "/home/me".to_string());
        fake_env.insert("USER".to_string(), "me".to_string());
        config.assign_environment(fake_env);

        let opts = config.for_host("foo");
        snapshot!(
            opts,
            r#"
{
    "hostname": "foo",
    "identityfile": "/home/me/.ssh/id_dsa /home/me/.ssh/id_ecdsa /home/me/.ssh/id_ed25519 /home/me/.ssh/id_rsa",
    "port": "22",
    "serveraliveinterval": "60",
    "user": "me",
    "userknownhostsfile": "/home/me/.ssh/known_hosts /home/me/.ssh/known_hosts2",
}
"#
        );
    }

    #[test]
    fn parse_proxy_command_tokens() {
        let mut config = Config::new();
        config.add_config_string(
            r#"
        Host foo
            ProxyCommand /usr/bin/corp-ssh-helper -dst_username=%r %h %p
            Port 2222
            "#,
        );
        let mut fake_env = ConfigMap::new();
        fake_env.insert("HOME".to_string(), "/home/me".to_string());
        fake_env.insert("USER".to_string(), "me".to_string());
        config.assign_environment(fake_env);

        let opts = config.for_host("foo");
        snapshot!(
            opts,
            r#"
{
    "hostname": "foo",
    "identityfile": "/home/me/.ssh/id_dsa /home/me/.ssh/id_ecdsa /home/me/.ssh/id_ed25519 /home/me/.ssh/id_rsa",
    "port": "2222",
    "proxycommand": "/usr/bin/corp-ssh-helper -dst_username=me foo 2222",
    "user": "me",
    "userknownhostsfile": "/home/me/.ssh/known_hosts /home/me/.ssh/known_hosts2",
}
"#
        );
    }

    #[test]
    fn parse_proxy_command() {
        let mut config = Config::new();
        config.add_config_string(
            r#"
        Host foo
            ProxyCommand /usr/bin/ssh-proxy-helper -oX=Y host 22
            "#,
        );

        snapshot!(
            &config,
            r#"
Config {
    config_files: [
        ParsedConfigFile {
            options: {},
            groups: [
                MatchGroup {
                    criteria: [
                        Host(
                            [
                                Pattern {
                                    negated: false,
                                    pattern: "^foo$",
                                    original: "foo",
                                    is_literal: true,
                                },
                            ],
                        ),
                    ],
                    context: FirstPass,
                    options: {
                        "proxycommand": "/usr/bin/ssh-proxy-helper -oX=Y host 22",
                    },
                },
            ],
            loaded_files: [],
        },
    ],
    options: {},
    tokens: {},
    environment: None,
}
"#
        );
    }

    #[test]
    fn parse_proxy_jump_specs() {
        assert_eq!(
            parse_proxy_jump(
                "jump,user@jump.example:2200,[2001:db8::1],root@[2001:db8::2]:2222,2001:db8::3"
            )
            .unwrap(),
            vec![
                ProxyJumpSpec {
                    user: None,
                    host: "jump".to_string(),
                    port: None,
                },
                ProxyJumpSpec {
                    user: Some("user".to_string()),
                    host: "jump.example".to_string(),
                    port: Some(2200),
                },
                ProxyJumpSpec {
                    user: None,
                    host: "2001:db8::1".to_string(),
                    port: None,
                },
                ProxyJumpSpec {
                    user: Some("root".to_string()),
                    host: "2001:db8::2".to_string(),
                    port: Some(2222),
                },
                ProxyJumpSpec {
                    user: None,
                    host: "2001:db8::3".to_string(),
                    port: None,
                },
            ]
        );
        assert_eq!(parse_proxy_jump("none").unwrap(), vec![]);
        assert_eq!(parse_proxy_jump("NONE").unwrap(), vec![]);

        for invalid in ["", "jump,", "@jump", "jump@", "jump:0", "[::1", "[::1]:x"] {
            assert!(parse_proxy_jump(invalid).is_err(), "accepted `{}`", invalid);
        }
    }

    #[test]
    fn resolve_proxy_jump_aliases() {
        let mut config = Config::new();
        config.add_config_string(
            r#"
        Host target
            ProxyJump jump,user@jump-with-port:2200,[2001:db8::1]:2222
        Host jump
            HostName bastion.example
            User bastion-user
            Port 2022
        Host jump-with-port
            HostName other-bastion.example
            User ignored-user
            Port 2023
        Host 2001:db8::1
            HostName 2001:db8::2
            User ipv6-user
            "#,
        );
        let mut fake_env = ConfigMap::new();
        fake_env.insert("USER".to_string(), "local-user".to_string());
        config.assign_environment(fake_env);

        let target = config.for_host("target");
        let jumps = config.resolve_proxy_jump(&target).unwrap();
        let endpoints: Vec<_> = jumps
            .iter()
            .map(|jump| {
                (
                    jump["user"].as_str(),
                    jump["hostname"].as_str(),
                    jump["port"].as_str(),
                )
            })
            .collect();
        assert_eq!(
            endpoints,
            vec![
                ("bastion-user", "bastion.example", "2022"),
                ("user", "other-bastion.example", "2200"),
                ("ipv6-user", "2001:db8::2", "2222"),
            ]
        );
    }

    #[test]
    fn resolve_route_keeps_jumps_separate_from_target() {
        let mut config = Config::new();
        config.add_config_string(
            r#"
        Host target
            HostName final.example
            ProxyJump jump
        Host jump
            HostName bastion.example
            User jump-user
            "#,
        );
        let target = config.for_host("target");
        let route = config.resolve_route(target).unwrap();

        assert_eq!(route.jumps().len(), 1);
        assert_eq!(route.jumps()[0]["hostname"], "bastion.example");
        assert_eq!(route.jumps()[0]["user"], "jump-user");
        assert_eq!(route.target()["hostname"], "final.example");
    }

    #[test]
    fn jump_host_keeps_its_own_proxy_command() {
        let mut config = Config::new();
        config.add_config_string(
            r#"
        Host target
            ProxyJump bastion
        Host bastion
            ProxyCommand cloudflared access ssh --hostname %h
            "#,
        );
        let route = config.resolve_route(config.for_host("target")).unwrap();

        assert_eq!(route.jumps().len(), 1);
        assert_eq!(
            route.jumps()[0]["proxycommand"],
            "cloudflared access ssh --hostname bastion"
        );
    }

    #[test]
    fn jump_host_proxy_jump_chains_before_it() {
        let mut config = Config::new();
        config.add_config_string(
            r#"
        Host target
            ProxyJump inner,second
        Host inner
            ProxyJump outer
        Host outer
            HostName outer.example
            ProxyCommand outer-proxy
        Host second
            ProxyJump ignored
            ProxyCommand ignored-proxy
            "#,
        );
        let route = config.resolve_route(config.for_host("target")).unwrap();

        let hosts: Vec<_> = route
            .jumps()
            .iter()
            .map(|jump| jump["hostname"].as_str())
            .collect();
        assert_eq!(hosts, vec!["outer.example", "inner", "second"]);
        assert_eq!(route.jumps()[0]["proxycommand"], "outer-proxy");
        for jump in route.jumps() {
            assert!(!jump.contains_key("proxyjump"), "{:?}", jump);
        }
        for jump in &route.jumps()[1..] {
            assert!(!jump.contains_key("proxycommand"), "{:?}", jump);
        }
    }

    #[test]
    fn proxy_jump_cycle_is_an_error() {
        let mut config = Config::new();
        config.add_config_string(
            r#"
        Host target
            ProxyJump a
        Host a
            ProxyJump b
        Host b
            ProxyJump a
            "#,
        );
        let err = config
            .resolve_route(config.for_host("target"))
            .unwrap_err()
            .to_string();
        assert_eq!(err, "ProxyJump cycle: a -> b -> a");
    }

    #[test]
    fn proxy_jump_none_resolves_to_no_jumps() {
        let mut config = Config::new();
        config.add_config_string("Host target\n    ProxyJump none");

        let target = config.for_host("target");
        assert!(config.resolve_proxy_jump(&target).unwrap().is_empty());
    }

    #[test]
    fn session_connect_rejects_effective_proxy_jump() {
        let mut config = ConfigMap::new();
        config.insert("proxyjump".to_string(), "jump".to_string());

        let err = match crate::Session::connect(config) {
            Ok(_) => panic!("Session::connect accepted ProxyJump"),
            Err(err) => err.to_string(),
        };
        assert!(err.contains("Config::resolve_route"));
        assert!(err.contains("Session::connect_route"));
    }

    #[test]
    fn proxy_jump_and_proxy_command_share_first_value_semantics() {
        for (options, expected, rejected) in [
            (
                "ProxyJump jump\n    ProxyCommand command",
                "proxyjump",
                "proxycommand",
            ),
            (
                "ProxyCommand command\n    ProxyJump jump",
                "proxycommand",
                "proxyjump",
            ),
        ] {
            let mut config = Config::new();
            config.add_config_string(&format!("Host target\n    {options}"));
            let target = config.for_host("target");
            assert!(target.contains_key(expected));
            assert!(!target.contains_key(rejected));
        }

        for (first, fallback, expected, rejected) in [
            (
                "ProxyJump jump",
                "ProxyCommand command",
                "proxyjump",
                "proxycommand",
            ),
            (
                "ProxyCommand command",
                "ProxyJump jump",
                "proxycommand",
                "proxyjump",
            ),
        ] {
            let mut config = Config::new();
            config.add_config_string(&format!("Host target\n    {first}\nHost *\n    {fallback}"));
            let target = config.for_host("target");
            assert!(target.contains_key(expected));
            assert!(!target.contains_key(rejected));
        }

        let mut config = Config::new();
        config.set_option("ProxyJump", "jump");
        config.set_option("ProxyJump", "replacement");
        config.set_option("ProxyCommand", "command");
        let target = config.for_host("target");
        assert_eq!(target["proxyjump"], "replacement");
        assert!(!target.contains_key("proxycommand"));
    }

    #[test]
    fn proxy_jump_expands_destination_tokens() {
        let mut config = Config::new();
        config.add_config_string(
            "Host target\n    HostName target.example\n    Port 2200\n    ProxyJump %h-jump:%p\n    LocalCommand jump=%j",
        );

        let target = config.for_host("target");
        assert_eq!(target["proxyjump"], "target.example-jump:2200");
        assert_eq!(target["localcommand"], "jump=target.example-jump:2200");
    }

    #[test]
    fn proxy_jump_token_uses_effective_value() {
        let mut config = Config::new();
        config.add_config_string(
            "Host target\n    ProxyJump user@jump:2200\n    LocalCommand jump=%j",
        );

        assert_eq!(
            config.for_host("target")["localcommand"],
            "jump=user@jump:2200"
        );
    }

    #[test]
    fn misc_tokens() {
        let mut config = Config::new();

        let mut fake_env = ConfigMap::new();
        fake_env.insert("HOME".to_string(), "/home/me".to_string());
        fake_env.insert("USER".to_string(), "me".to_string());
        fake_env.insert("WEZTERM_SSH_UID".to_string(), "1000".to_string());
        config.assign_environment(fake_env);

        config.add_config_string(
            r#"
        Host target-host
            LocalCommand C=%C d=%d h=%h i=%i L=%L l=%L n=%n p=%p r=%r T=%T u=%u
            "#,
        );

        let opts = config.for_host("target-host");
        snapshot!(
            opts,
            r#"
{
    "hostname": "target-host",
    "identityfile": "/home/me/.ssh/id_dsa /home/me/.ssh/id_ecdsa /home/me/.ssh/id_ed25519 /home/me/.ssh/id_rsa",
    "localcommand": "C=fabc202dda3f2f6db142a44b6c503c9f68c0067640b8890ba424cdf2dcdb4f35 d=/home/me h=target-host i=1000 L=localhost l=localhost n=target-host p=22 r=me T=NONE u=me",
    "port": "22",
    "user": "me",
    "userknownhostsfile": "/home/me/.ssh/known_hosts /home/me/.ssh/known_hosts2",
}
"#
        );
    }

    #[test]
    fn parse_user() {
        let mut config = Config::new();

        let mut fake_env = ConfigMap::new();
        fake_env.insert("HOME".to_string(), "/home/me".to_string());
        fake_env.insert("USER".to_string(), "me".to_string());
        config.assign_environment(fake_env);

        config.add_config_string(
            r#"
        Host foo
            HostName 10.0.0.1
            User foo
            IdentityFile "%d/.ssh/id_pub.dsa"
            "#,
        );

        snapshot!(
            &config,
            r#"
Config {
    config_files: [
        ParsedConfigFile {
            options: {},
            groups: [
                MatchGroup {
                    criteria: [
                        Host(
                            [
                                Pattern {
                                    negated: false,
                                    pattern: "^foo$",
                                    original: "foo",
                                    is_literal: true,
                                },
                            ],
                        ),
                    ],
                    context: FirstPass,
                    options: {
                        "hostname": "10.0.0.1",
                        "identityfile": "%d/.ssh/id_pub.dsa",
                        "user": "foo",
                    },
                },
            ],
            loaded_files: [],
        },
    ],
    options: {},
    tokens: {},
    environment: Some(
        {
            "HOME": "/home/me",
            "USER": "me",
        },
    ),
}
"#
        );

        let opts = config.for_host("foo");
        snapshot!(
            opts,
            r#"
{
    "hostname": "10.0.0.1",
    "identityfile": "/home/me/.ssh/id_pub.dsa",
    "port": "22",
    "user": "foo",
    "userknownhostsfile": "/home/me/.ssh/known_hosts /home/me/.ssh/known_hosts2",
}
"#
        );
    }

    #[test]
    fn hostname_expansion() {
        let mut config = Config::new();

        let mut fake_env = ConfigMap::new();
        fake_env.insert("HOME".to_string(), "/home/me".to_string());
        fake_env.insert("USER".to_string(), "me".to_string());
        config.assign_environment(fake_env);

        config.add_config_string(
            r#"
        Host foo0 foo1 foo2
            HostName server-%h
            "#,
        );

        let opts = config.for_host("foo0");
        snapshot!(
            opts,
            r#"
{
    "hostname": "server-foo0",
    "identityfile": "/home/me/.ssh/id_dsa /home/me/.ssh/id_ecdsa /home/me/.ssh/id_ed25519 /home/me/.ssh/id_rsa",
    "port": "22",
    "user": "me",
    "userknownhostsfile": "/home/me/.ssh/known_hosts /home/me/.ssh/known_hosts2",
}
"#
        );

        let opts = config.for_host("foo1");
        snapshot!(
            opts,
            r#"
{
    "hostname": "server-foo1",
    "identityfile": "/home/me/.ssh/id_dsa /home/me/.ssh/id_ecdsa /home/me/.ssh/id_ed25519 /home/me/.ssh/id_rsa",
    "port": "22",
    "user": "me",
    "userknownhostsfile": "/home/me/.ssh/known_hosts /home/me/.ssh/known_hosts2",
}
"#
        );

        let opts = config.for_host("foo2");
        snapshot!(
            opts,
            r#"
{
    "hostname": "server-foo2",
    "identityfile": "/home/me/.ssh/id_dsa /home/me/.ssh/id_ecdsa /home/me/.ssh/id_ed25519 /home/me/.ssh/id_rsa",
    "port": "22",
    "user": "me",
    "userknownhostsfile": "/home/me/.ssh/known_hosts /home/me/.ssh/known_hosts2",
}
"#
        );
    }

    #[test]
    fn parse_proxy_command_hostname_expansion() {
        let mut config = Config::new();

        let mut fake_env = ConfigMap::new();
        fake_env.insert("HOME".to_string(), "/home/me".to_string());
        fake_env.insert("USER".to_string(), "me".to_string());
        config.assign_environment(fake_env);

        config.add_config_string(
            r#"
        Host foo
            HostName server-%h
            ProxyCommand nc -x localhost:1080 %h %p
            "#,
        );

        let opts = config.for_host("foo");
        snapshot!(
            opts,
            r#"
{
    "hostname": "server-foo",
    "identityfile": "/home/me/.ssh/id_dsa /home/me/.ssh/id_ecdsa /home/me/.ssh/id_ed25519 /home/me/.ssh/id_rsa",
    "port": "22",
    "proxycommand": "nc -x localhost:1080 server-foo 22",
    "user": "me",
    "userknownhostsfile": "/home/me/.ssh/known_hosts /home/me/.ssh/known_hosts2",
}
"#
        );
    }

    #[test]
    fn multiple_identityfile() {
        let mut config = Config::new();

        let mut fake_env = ConfigMap::new();
        fake_env.insert("HOME".to_string(), "/home/me".to_string());
        fake_env.insert("USER".to_string(), "me".to_string());
        config.assign_environment(fake_env);

        config.add_config_string(
            r#"
        Host foo
            HostName 10.0.0.1
            User foo
            IdentityFile "~/.ssh/id_pub.dsa"
            IdentityFile "~/.ssh/id_pub.rsa"
            "#,
        );

        let opts = config.for_host("foo");
        snapshot!(
            opts,
            r#"
{
    "hostname": "10.0.0.1",
    "identityfile": "/home/me/.ssh/id_pub.dsa /home/me/.ssh/id_pub.rsa",
    "port": "22",
    "user": "foo",
    "userknownhostsfile": "/home/me/.ssh/known_hosts /home/me/.ssh/known_hosts2",
}
"#
        );
    }

    #[test]
    fn sub_tilde() {
        let mut config = Config::new();

        let mut fake_env = ConfigMap::new();
        fake_env.insert("HOME".to_string(), "/home/me".to_string());
        fake_env.insert("USER".to_string(), "me".to_string());
        config.assign_environment(fake_env);

        config.add_config_string(
            r#"
        Host foo
            HostName 10.0.0.1
            User foo
            IdentityFile "~/.ssh/id_pub.dsa"
            "#,
        );

        let opts = config.for_host("foo");
        snapshot!(
            opts,
            r#"
{
    "hostname": "10.0.0.1",
    "identityfile": "/home/me/.ssh/id_pub.dsa",
    "port": "22",
    "user": "foo",
    "userknownhostsfile": "/home/me/.ssh/known_hosts /home/me/.ssh/known_hosts2",
}
"#
        );
    }

    #[test]
    fn parse_match() {
        let mut config = Config::new();

        let mut fake_env = ConfigMap::new();
        fake_env.insert("HOME".to_string(), "/home/me".to_string());
        fake_env.insert("USER".to_string(), "me".to_string());
        config.assign_environment(fake_env);

        config.add_config_string(
            r#"
        # I am a comment
        Something first
        # the prior Something takes precedence
        Something ignored
        Match Host 192.168.1.8,wopr
            FowardAgent yes
            IdentityFile "%d/.ssh/id_pub.dsa"

        Match Host !a.b,*.b User fred
            ForwardAgent no
            IdentityAgent "${HOME}/.ssh/agent"

        Match Host !a.b,*.b User me
            ForwardAgent no
            IdentityAgent "${HOME}/.ssh/agent-me"

        Host *
            Something  else
            "#,
        );

        snapshot!(
            &config,
            r#"
Config {
    config_files: [
        ParsedConfigFile {
            options: {
                "something": "first",
            },
            groups: [
                MatchGroup {
                    criteria: [
                        Host(
                            [
                                Pattern {
                                    negated: false,
                                    pattern: "^192\\.168\\.1\\.8$",
                                    original: "192.168.1.8",
                                    is_literal: true,
                                },
                                Pattern {
                                    negated: false,
                                    pattern: "^wopr$",
                                    original: "wopr",
                                    is_literal: true,
                                },
                            ],
                        ),
                    ],
                    context: FirstPass,
                    options: {
                        "fowardagent": "yes",
                        "identityfile": "%d/.ssh/id_pub.dsa",
                    },
                },
                MatchGroup {
                    criteria: [
                        Host(
                            [
                                Pattern {
                                    negated: true,
                                    pattern: "^a\\.b$",
                                    original: "a.b",
                                    is_literal: true,
                                },
                                Pattern {
                                    negated: false,
                                    pattern: "^.*\\.b$",
                                    original: "*.b",
                                    is_literal: false,
                                },
                            ],
                        ),
                        User(
                            [
                                Pattern {
                                    negated: false,
                                    pattern: "^fred$",
                                    original: "fred",
                                    is_literal: true,
                                },
                            ],
                        ),
                    ],
                    context: FirstPass,
                    options: {
                        "forwardagent": "no",
                        "identityagent": "${HOME}/.ssh/agent",
                    },
                },
                MatchGroup {
                    criteria: [
                        Host(
                            [
                                Pattern {
                                    negated: true,
                                    pattern: "^a\\.b$",
                                    original: "a.b",
                                    is_literal: true,
                                },
                                Pattern {
                                    negated: false,
                                    pattern: "^.*\\.b$",
                                    original: "*.b",
                                    is_literal: false,
                                },
                            ],
                        ),
                        User(
                            [
                                Pattern {
                                    negated: false,
                                    pattern: "^me$",
                                    original: "me",
                                    is_literal: true,
                                },
                            ],
                        ),
                    ],
                    context: FirstPass,
                    options: {
                        "forwardagent": "no",
                        "identityagent": "${HOME}/.ssh/agent-me",
                    },
                },
                MatchGroup {
                    criteria: [
                        Host(
                            [
                                Pattern {
                                    negated: false,
                                    pattern: "^.*$",
                                    original: "*",
                                    is_literal: false,
                                },
                            ],
                        ),
                    ],
                    context: FirstPass,
                    options: {
                        "something": "else",
                    },
                },
            ],
            loaded_files: [],
        },
    ],
    options: {},
    tokens: {},
    environment: Some(
        {
            "HOME": "/home/me",
            "USER": "me",
        },
    ),
}
"#
        );

        snapshot!(
            config.enumerate_hosts(),
            r#"
[
    "192.168.1.8",
    "wopr",
]
"#
        );

        let opts = config.for_host("random");
        snapshot!(
            opts,
            r#"
{
    "hostname": "random",
    "identityfile": "/home/me/.ssh/id_dsa /home/me/.ssh/id_ecdsa /home/me/.ssh/id_ed25519 /home/me/.ssh/id_rsa",
    "port": "22",
    "something": "first",
    "user": "me",
    "userknownhostsfile": "/home/me/.ssh/known_hosts /home/me/.ssh/known_hosts2",
}
"#
        );

        let opts = config.for_host("192.168.1.8");
        snapshot!(
            opts,
            r#"
{
    "fowardagent": "yes",
    "hostname": "192.168.1.8",
    "identityfile": "/home/me/.ssh/id_pub.dsa",
    "port": "22",
    "something": "first",
    "user": "me",
    "userknownhostsfile": "/home/me/.ssh/known_hosts /home/me/.ssh/known_hosts2",
}
"#
        );

        let opts = config.for_host("a.b");
        snapshot!(
            opts,
            r#"
{
    "hostname": "a.b",
    "identityfile": "/home/me/.ssh/id_dsa /home/me/.ssh/id_ecdsa /home/me/.ssh/id_ed25519 /home/me/.ssh/id_rsa",
    "port": "22",
    "something": "first",
    "user": "me",
    "userknownhostsfile": "/home/me/.ssh/known_hosts /home/me/.ssh/known_hosts2",
}
"#
        );

        let opts = config.for_host("b.b");
        snapshot!(
            opts,
            r#"
{
    "forwardagent": "no",
    "hostname": "b.b",
    "identityagent": "/home/me/.ssh/agent-me",
    "identityfile": "/home/me/.ssh/id_dsa /home/me/.ssh/id_ecdsa /home/me/.ssh/id_ed25519 /home/me/.ssh/id_rsa",
    "port": "22",
    "something": "first",
    "user": "me",
    "userknownhostsfile": "/home/me/.ssh/known_hosts /home/me/.ssh/known_hosts2",
}
"#
        );

        let mut fake_env = ConfigMap::new();
        fake_env.insert("HOME".to_string(), "/home/fred".to_string());
        fake_env.insert("USER".to_string(), "fred".to_string());
        config.assign_environment(fake_env);

        let opts = config.for_host("b.b");
        snapshot!(
            opts,
            r#"
{
    "forwardagent": "no",
    "hostname": "b.b",
    "identityagent": "/home/fred/.ssh/agent",
    "identityfile": "/home/fred/.ssh/id_dsa /home/fred/.ssh/id_ecdsa /home/fred/.ssh/id_ed25519 /home/fred/.ssh/id_rsa",
    "port": "22",
    "something": "first",
    "user": "fred",
    "userknownhostsfile": "/home/fred/.ssh/known_hosts /home/fred/.ssh/known_hosts2",
}
"#
        );
    }

    #[test]
    fn parse_simple() {
        let mut config = Config::new();

        let mut fake_env = ConfigMap::new();
        fake_env.insert("HOME".to_string(), "/home/me".to_string());
        fake_env.insert("USER".to_string(), "me".to_string());
        config.assign_environment(fake_env);

        config.add_config_string(
            r#"
        # I am a comment
        Something first
        # the prior Something takes precedence
        Something ignored
        Host 192.168.1.8 wopr
            FowardAgent yes
            IdentityFile "%d/.ssh/id_pub.dsa"

        Host !a.b *.b
            ForwardAgent no
            IdentityAgent "${HOME}/.ssh/agent"

        Host *
            Something  else
            "#,
        );

        snapshot!(
            &config,
            r#"
Config {
    config_files: [
        ParsedConfigFile {
            options: {
                "something": "first",
            },
            groups: [
                MatchGroup {
                    criteria: [
                        Host(
                            [
                                Pattern {
                                    negated: false,
                                    pattern: "^192\\.168\\.1\\.8$",
                                    original: "192.168.1.8",
                                    is_literal: true,
                                },
                                Pattern {
                                    negated: false,
                                    pattern: "^wopr$",
                                    original: "wopr",
                                    is_literal: true,
                                },
                            ],
                        ),
                    ],
                    context: FirstPass,
                    options: {
                        "fowardagent": "yes",
                        "identityfile": "%d/.ssh/id_pub.dsa",
                    },
                },
                MatchGroup {
                    criteria: [
                        Host(
                            [
                                Pattern {
                                    negated: true,
                                    pattern: "^a\\.b$",
                                    original: "a.b",
                                    is_literal: true,
                                },
                                Pattern {
                                    negated: false,
                                    pattern: "^.*\\.b$",
                                    original: "*.b",
                                    is_literal: false,
                                },
                            ],
                        ),
                    ],
                    context: FirstPass,
                    options: {
                        "forwardagent": "no",
                        "identityagent": "${HOME}/.ssh/agent",
                    },
                },
                MatchGroup {
                    criteria: [
                        Host(
                            [
                                Pattern {
                                    negated: false,
                                    pattern: "^.*$",
                                    original: "*",
                                    is_literal: false,
                                },
                            ],
                        ),
                    ],
                    context: FirstPass,
                    options: {
                        "something": "else",
                    },
                },
            ],
            loaded_files: [],
        },
    ],
    options: {},
    tokens: {},
    environment: Some(
        {
            "HOME": "/home/me",
            "USER": "me",
        },
    ),
}
"#
        );

        let opts = config.for_host("random");
        snapshot!(
            opts,
            r#"
{
    "hostname": "random",
    "identityfile": "/home/me/.ssh/id_dsa /home/me/.ssh/id_ecdsa /home/me/.ssh/id_ed25519 /home/me/.ssh/id_rsa",
    "port": "22",
    "something": "first",
    "user": "me",
    "userknownhostsfile": "/home/me/.ssh/known_hosts /home/me/.ssh/known_hosts2",
}
"#
        );

        let opts = config.for_host("192.168.1.8");
        snapshot!(
            opts,
            r#"
{
    "fowardagent": "yes",
    "hostname": "192.168.1.8",
    "identityfile": "/home/me/.ssh/id_pub.dsa",
    "port": "22",
    "something": "first",
    "user": "me",
    "userknownhostsfile": "/home/me/.ssh/known_hosts /home/me/.ssh/known_hosts2",
}
"#
        );

        let opts = config.for_host("a.b");
        snapshot!(
            opts,
            r#"
{
    "hostname": "a.b",
    "identityfile": "/home/me/.ssh/id_dsa /home/me/.ssh/id_ecdsa /home/me/.ssh/id_ed25519 /home/me/.ssh/id_rsa",
    "port": "22",
    "something": "first",
    "user": "me",
    "userknownhostsfile": "/home/me/.ssh/known_hosts /home/me/.ssh/known_hosts2",
}
"#
        );

        let opts = config.for_host("b.b");
        snapshot!(
            opts,
            r#"
{
    "forwardagent": "no",
    "hostname": "b.b",
    "identityagent": "/home/me/.ssh/agent",
    "identityfile": "/home/me/.ssh/id_dsa /home/me/.ssh/id_ecdsa /home/me/.ssh/id_ed25519 /home/me/.ssh/id_rsa",
    "port": "22",
    "something": "first",
    "user": "me",
    "userknownhostsfile": "/home/me/.ssh/known_hosts /home/me/.ssh/known_hosts2",
}
"#
        );
    }
}
