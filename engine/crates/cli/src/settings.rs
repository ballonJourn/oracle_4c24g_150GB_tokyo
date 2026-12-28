//! Turning flags, environment and the `.env` file into a launch plan.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use oci_arm_catcher_core::api::{A1_FLEX, ShapeConfig, SourceDetails, VnicDetails};
use oci_arm_catcher_core::expand_home;
use oci_arm_catcher_core::{LaunchDetails, Plan};

use crate::args::{CommonArgs, LaunchArgs};
use crate::exit::UsageError;
use crate::files::{self, Kind};
use oci_arm_catcher_core::{clean, is_ocid, is_region};

/// Default wait between attempts: polite, and plenty fast for capacity that frees up in
/// windows of minutes.
const DEFAULT_INTERVAL: f64 = 300.0;

// Fork hardening: bounds that keep a typo from hammering the API or launching a large,
// billable instance.
/// Shortest allowed wait between attempts (seconds). Fast polling is made tolerable by the
/// catcher's automatic back-off on 429 and by running the duplicate guard at most every
/// [`GUARD_EVERY`] (plus after any attempt with an unknown outcome).
pub const MIN_INTERVAL: f64 = 1.0;
/// Longest allowed wait between attempts (seconds).
pub const MAX_INTERVAL: f64 = 86_400.0;
/// Duplicate-guard cadence when attempts are frequent.
pub const GUARD_EVERY: Duration = Duration::from_secs(60);
/// A1.Flex sizes this tool will request: the free-tier ceiling of 4 OCPU / 24 GB.
pub const MAX_OCPUS: f32 = 4.0;
/// See [`MAX_OCPUS`].
pub const MAX_MEMORY_GB: f32 = 24.0;
/// Boot volume bounds (OCI minimum 50 GB; free block storage is 200 GB in total).
pub const BOOT_GB_RANGE: std::ops::RangeInclusive<u64> = 50..=200;

/// `KEY=value` pairs from a `.env` file.
pub type EnvFile = HashMap<String, String>;

/// Read the settings file named by `--env-file`. Fork: there is no implicit `./.env`, and the
/// file must not be writable by other users (it chooses the SSH key that gets root).
pub fn load_env_file(common: &CommonArgs) -> Result<(Option<PathBuf>, EnvFile)> {
    let Some(path) = common.env_file.clone() else {
        return Ok((None, EnvFile::new()));
    };
    files::check(&path, "settings file", Kind::Trusted)?;
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("cannot read {}", path.display()))?;
    Ok((Some(path), parse_env(&text)))
}

/// Parse `KEY=value` lines the way the shell scripts read them: `#` comments, optional
/// `export`, optional quotes, and `$HOME` / `${HOME}` / `%USERPROFILE%` expanded.
pub fn parse_env(text: &str) -> EnvFile {
    let home = dirs_home();
    let mut vars = EnvFile::new();
    for line in text.lines() {
        let line = line.trim();
        let line = line.strip_prefix("export ").unwrap_or(line);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let value = env_value(value);
        let value = value
            .replace("${HOME}", &home)
            .replace("$HOME", &home)
            .replace("%USERPROFILE%", &home);
        vars.insert(key.to_owned(), value);
    }
    vars
}

/// The value part of a line: quoted up to the closing quote, otherwise up to a ` #` comment.
/// `discover` writes `IMAGE_ID="ocid1..."  # Oracle Linux ...`, so both forms carry comments.
fn env_value(raw: &str) -> &str {
    let raw = raw.trim();
    for quote in ['"', '\''] {
        if let Some(rest) = raw.strip_prefix(quote)
            && let Some(end) = rest.find(quote)
        {
            return &rest[..end];
        }
    }
    let end = raw
        .char_indices()
        .find(|&(i, c)| c == '#' && (i == 0 || raw[..i].ends_with(char::is_whitespace)))
        .map_or(raw.len(), |(i, _)| i);
    raw[..end].trim_end()
}

fn dirs_home() -> String {
    expand_home("~").to_string_lossy().into_owned()
}

/// A flag/env value, else the `.env` value, parsed.
fn pick<T: std::str::FromStr>(flag: Option<T>, file: &EnvFile, key: &str) -> Result<Option<T>>
where
    T::Err: std::fmt::Display,
{
    if flag.is_some() {
        return Ok(flag);
    }
    match file.get(key).map(|v| v.trim()).filter(|v| !v.is_empty()) {
        None => Ok(None),
        Some(raw) => raw
            .parse()
            .map(Some)
            .map_err(|e| UsageError::new(format!("{key}={raw:?}: {e}")).into()),
    }
}

/// Build the launch plan, reporting every missing setting at once.
pub fn plan(args: &LaunchArgs, file: &EnvFile) -> Result<Plan> {
    let compartment_id = pick(args.compartment_id.clone(), file, "COMPARTMENT_ID")?;
    // The scripts accept a single AVAILABILITY_DOMAIN or a rotating AVAILABILITY_DOMAINS list;
    // the list wins when both are set.
    let ads = pick(
        args.availability_domains.clone(),
        file,
        "AVAILABILITY_DOMAINS",
    )?
    .or(pick(None::<String>, file, "AVAILABILITY_DOMAIN")?)
    .or_else(|| std::env::var("AVAILABILITY_DOMAIN").ok());
    let subnet_id = pick(args.subnet_id.clone(), file, "SUBNET_ID")?;
    let image_id = pick(args.image_id.clone(), file, "IMAGE_ID")?;
    let ssh_key_file = pick(args.ssh_key_file.clone(), file, "SSH_KEY_FILE")?;
    let ocpus = pick(args.ocpus, file, "OCPUS")?;
    let memory_gb = pick(args.memory_gb, file, "MEMORY_GB")?;
    let display_name =
        pick(args.display_name.clone(), file, "DISPLAY_NAME")?.unwrap_or("arm-free-1".into());
    let boot_volume_gb = pick(args.boot_volume_gb, file, "BOOT_VOLUME_GB")?;
    let boot_volume_vpus = pick(args.boot_volume_vpus, file, "BOOT_VOLUME_VPUS_PER_GB")?;
    let interval = pick(args.retry_interval, file, "RETRY_INTERVAL")?.unwrap_or(DEFAULT_INTERVAL);
    let max_attempts = pick(args.max_attempts, file, "MAX_ATTEMPTS")?;

    let availability_domains: Vec<String> = ads
        .iter()
        .flat_map(|list| list.split(','))
        .map(str::trim)
        .filter(|ad| !ad.is_empty())
        .map(str::to_owned)
        .collect();

    let mut missing = Vec::new();
    for (name, set) in [
        ("COMPARTMENT_ID", compartment_id.is_some()),
        ("AVAILABILITY_DOMAIN(S)", !availability_domains.is_empty()),
        ("SUBNET_ID", subnet_id.is_some()),
        ("IMAGE_ID", image_id.is_some()),
        ("SSH_KEY_FILE", ssh_key_file.is_some()),
        ("OCPUS", ocpus.is_some()),
        ("MEMORY_GB", memory_gb.is_some()),
    ] {
        if !set {
            missing.push(name);
        }
    }
    if !missing.is_empty() {
        bail!(UsageError::new(format!(
            "missing settings: {}\n\
             Put them in .env (see .env.example) or pass them as flags; \
             `oci-arm-catcher discover` prints most of them.",
            missing.join(", ")
        )));
    }

    let mut bad = Vec::new();
    let compartment = compartment_id.as_deref().unwrap_or_default();
    if !(is_ocid(compartment, "tenancy") || is_ocid(compartment, "compartment")) {
        bad.push(format!(
            "COMPARTMENT_ID {:?} is not a tenancy/compartment OCID",
            clean(compartment, 80)
        ));
    }
    for (key, value, kind) in [
        ("SUBNET_ID", &subnet_id, "subnet"),
        ("IMAGE_ID", &image_id, "image"),
    ] {
        let value = value.as_deref().unwrap_or_default();
        if !is_ocid(value, kind) {
            bad.push(format!(
                "{key} {:?} is not an ocid1.{kind}... OCID",
                clean(value, 80)
            ));
        }
    }
    for ad in &availability_domains {
        if !is_availability_domain(ad) {
            bad.push(format!(
                "availability domain {:?} should look like Abcd:AP-TOKYO-1-AD-1",
                clean(ad, 80)
            ));
        }
    }
    let (o, m) = (ocpus.unwrap_or_default(), memory_gb.unwrap_or_default());
    if !(o.is_finite() && o.fract() == 0.0 && (1.0..=MAX_OCPUS).contains(&o)) {
        bad.push(format!(
            "OCPUS={o} must be a whole number from 1 to {MAX_OCPUS}"
        ));
    }
    if !(m.is_finite() && m.fract() == 0.0 && (1.0..=MAX_MEMORY_GB).contains(&m)) {
        bad.push(format!(
            "MEMORY_GB={m} must be a whole number from 1 to {MAX_MEMORY_GB}"
        ));
    } else if o >= 1.0 && m > o * 64.0 {
        bad.push(format!(
            "MEMORY_GB={m} exceeds the A1 maximum of 64 GB per OCPU"
        ));
    }
    if let Some(gb) = boot_volume_gb
        && !BOOT_GB_RANGE.contains(&gb)
    {
        bad.push(format!(
            "BOOT_VOLUME_GB={gb} must be {}..={}",
            BOOT_GB_RANGE.start(),
            BOOT_GB_RANGE.end()
        ));
    }
    if let Some(v) = boot_volume_vpus
        && !(v % 10 == 0 && (10..=120).contains(&v))
    {
        bad.push(format!(
            "BOOT_VOLUME_VPUS_PER_GB={v} must be 10 (Balanced), 20, or 30..120 in steps of 10 (OCI maximum is 120)"
        ));
    }
    // Against the loopback test mock (the only endpoint override the client accepts) even
    // shorter intervals are fine: nothing real can be hammered.
    let min_interval = if std::env::var_os(oci_arm_catcher_core::client::ENDPOINT_OVERRIDE_VAR)
        .is_some_and(|v| !v.is_empty())
    {
        0.05
    } else {
        MIN_INTERVAL
    };
    if !(interval.is_finite() && (min_interval..=MAX_INTERVAL).contains(&interval)) {
        bad.push(format!(
            "RETRY_INTERVAL={interval} must be {min_interval}..={MAX_INTERVAL} seconds (decimals allowed, e.g. 1.5)"
        ));
    }
    if max_attempts == Some(0) {
        bad.push("MAX_ATTEMPTS must be at least 1".to_owned());
    }
    if display_name.is_empty()
        || display_name.len() > 100
        || display_name.chars().any(char::is_control)
    {
        bad.push("DISPLAY_NAME must be 1-100 printable characters".to_owned());
    }
    if !bad.is_empty() {
        bail!(UsageError::new(format!(
            "invalid settings:\n  {}",
            bad.join("\n  ")
        )));
    }

    let ssh_key_file = expand_home(&ssh_key_file.unwrap_or_default());
    let ssh_key = read_public_key(&ssh_key_file)?;

    Ok(Plan {
        details: LaunchDetails {
            availability_domain: String::new(),
            compartment_id: compartment_id.unwrap_or_default(),
            display_name,
            shape: A1_FLEX.to_owned(),
            shape_config: ShapeConfig {
                ocpus: ocpus.unwrap_or_default(),
                memory_in_gbs: memory_gb.unwrap_or_default(),
            },
            source_details: SourceDetails {
                source_type: "image".to_owned(),
                image_id: image_id.unwrap_or_default(),
                boot_volume_size_in_gbs: boot_volume_gb,
                boot_volume_vpus_per_gb: boot_volume_vpus,
            },
            create_vnic_details: VnicDetails {
                subnet_id: subnet_id.unwrap_or_default(),
                assign_public_ip: true,
            },
            metadata: BTreeMap::from([("ssh_authorized_keys".to_owned(), ssh_key)]),
        },
        availability_domains,
        interval: Duration::from_secs_f64(interval),
        max_attempts,
        guard_every: GUARD_EVERY,
    })
}

/// `Abcd:AP-TOKYO-1-AD-1`.
pub fn is_availability_domain(ad: &str) -> bool {
    let Some((prefix, name)) = ad.split_once(':') else {
        return false;
    };
    !prefix.is_empty()
        && prefix.len() <= 16
        && prefix.chars().all(|c| c.is_ascii_alphanumeric())
        && name.len() <= 40
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '-')
        && name
            .rsplit_once("-AD-")
            .is_some_and(|(_, n)| matches!(n, "1" | "2" | "3"))
}

/// Fork: settings that must agree with the OCI profile's region. `EXPECT_REGION` in the
/// settings file pins the region (this deployment: ap-tokyo-1); regional OCIDs and the AD
/// name must belong to the profile's region either way.
pub fn check_region(plan: &Plan, file: &EnvFile, region: &str) -> Result<()> {
    let mut bad = Vec::new();
    if let Some(expected) = file
        .get("EXPECT_REGION")
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
    {
        if !is_region(expected) {
            bad.push(format!(
                "EXPECT_REGION {:?} is not a region id",
                clean(expected, 40)
            ));
        } else if expected != region {
            bad.push(format!(
                "OCI profile region is {region}, but EXPECT_REGION={expected}"
            ));
        }
    }
    let d = &plan.details;
    for (key, ocid) in [
        ("SUBNET_ID", &d.create_vnic_details.subnet_id),
        ("IMAGE_ID", &d.source_details.image_id),
    ] {
        let segment = ocid.split('.').nth(3).unwrap_or_default();
        if !segment.is_empty() && segment != region {
            bad.push(format!("{key} belongs to {segment}, not {region}"));
        }
    }
    let ad_region = region.to_ascii_uppercase();
    for ad in &plan.availability_domains {
        if !ad.contains(&format!(":{ad_region}-AD-")) {
            bad.push(format!("availability domain {ad} is not in {region}"));
        }
    }
    if bad.is_empty() {
        Ok(())
    } else {
        bail!(UsageError::new(format!(
            "settings do not match the region:\n  {}",
            bad.join("\n  ")
        )))
    }
}

/// The public key(s) to put on the instance: an authorized_keys-style file only, so a typo
/// cannot ship a private key or some unrelated file into instance metadata.
fn read_public_key(path: &Path) -> Result<String> {
    files::check(path, "SSH public key", Kind::Trusted)?;
    let key = std::fs::read_to_string(path)
        .map_err(|e| UsageError::new(format!("SSH public key {}: {e}", path.display())))?;
    if key.contains("PRIVATE KEY") {
        bail!(UsageError::new(format!(
            "{} is a private key; SSH_KEY_FILE must be the .pub file",
            path.display()
        )));
    }
    if key.len() > 16 * 1024 {
        bail!(UsageError::new(format!(
            "{} is too large for an SSH public key file",
            path.display()
        )));
    }
    const ALGOS: &[&str] = &[
        "ssh-ed25519 ",
        "ssh-rsa ",
        "ecdsa-sha2-nistp256 ",
        "ecdsa-sha2-nistp384 ",
        "ecdsa-sha2-nistp521 ",
        "sk-ssh-ed25519@openssh.com ",
        "sk-ecdsa-sha2-nistp256@openssh.com ",
    ];
    let lines: Vec<&str> = key
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    if lines.is_empty()
        || !lines
            .iter()
            .all(|l| ALGOS.iter().any(|a| l.starts_with(a)) && !l.chars().any(char::is_control))
    {
        bail!(UsageError::new(format!(
            "{} is not an SSH public key file (expected lines like `ssh-ed25519 AAAA... comment`)",
            path.display()
        )));
    }
    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_with_key(dir: &Path) -> EnvFile {
        let key = dir.join("id.pub");
        std::fs::write(&key, "ssh-ed25519 AAAA test\n").unwrap();
        parse_env(&format!(
            r#"
# comment
COMPARTMENT_ID="ocid1.tenancy.oc1..t"
AVAILABILITY_DOMAIN="Abcd:EU-AMSTERDAM-1-AD-1"
SUBNET_ID='ocid1.subnet.oc1..s'
IMAGE_ID=ocid1.image.oc1..i
export SSH_KEY_FILE="{}"
OCPUS=2
MEMORY_GB=12
"#,
            key.display()
        ))
    }

    #[test]
    fn parses_script_style_env_files() {
        let vars = parse_env("A=\"1\"\nB='two'\nexport C=3\n# D=4\nE=$HOME/x\nbad line\n");
        assert_eq!(vars["A"], "1");
        assert_eq!(vars["B"], "two");
        assert_eq!(vars["C"], "3");
        assert!(!vars.contains_key("D"));
        assert_eq!(vars["E"], format!("{}/x", dirs_home()));
    }

    #[test]
    fn trailing_comments_are_not_part_of_the_value() {
        // As `discover` prints it (issue #14).
        let vars = parse_env(concat!(
            "IMAGE_ID=\"ocid1.image.oc1..i\"  # Oracle-Linux-9-aarch64\n",
            "SUBNET_ID='ocid1.subnet.oc1..s' # public\n",
            "OCPUS=2 # cores\n",
            "TAG=a#b\n",
            "EMPTY= # nothing\n",
            "HASH=\"x # y\"\n",
        ));
        assert_eq!(vars["IMAGE_ID"], "ocid1.image.oc1..i");
        assert_eq!(vars["SUBNET_ID"], "ocid1.subnet.oc1..s");
        assert_eq!(vars["OCPUS"], "2");
        assert_eq!(vars["TAG"], "a#b");
        assert_eq!(vars["EMPTY"], "");
        assert_eq!(vars["HASH"], "x # y");
    }

    #[test]
    fn builds_a_plan_from_env_file() {
        let dir = tempfile::tempdir().unwrap();
        let plan = plan(&LaunchArgs::default(), &env_with_key(dir.path())).unwrap();
        assert_eq!(plan.availability_domains, ["Abcd:EU-AMSTERDAM-1-AD-1"]);
        assert_eq!(plan.details.shape_config.ocpus, 2.0);
        assert_eq!(plan.details.display_name, "arm-free-1");
        assert_eq!(
            plan.details.metadata["ssh_authorized_keys"],
            "ssh-ed25519 AAAA test"
        );
        assert_eq!(plan.interval, Duration::from_secs(300));
        assert_eq!(plan.details.source_details.boot_volume_size_in_gbs, None);
    }

    #[test]
    fn flags_override_file_and_ad_list_wins() {
        let dir = tempfile::tempdir().unwrap();
        let mut file = env_with_key(dir.path());
        file.insert(
            "AVAILABILITY_DOMAINS".into(),
            "Abcd:EU-AMSTERDAM-1-AD-1, Abcd:EU-AMSTERDAM-1-AD-2,".into(),
        );
        file.insert("BOOT_VOLUME_GB".into(), "100".into());
        let args = LaunchArgs {
            ocpus: Some(4.0),
            ..LaunchArgs::default()
        };
        let plan = plan(&args, &file).unwrap();
        assert_eq!(plan.details.shape_config.ocpus, 4.0);
        assert_eq!(
            plan.availability_domains,
            ["Abcd:EU-AMSTERDAM-1-AD-1", "Abcd:EU-AMSTERDAM-1-AD-2"]
        );
        assert_eq!(
            plan.details.source_details.boot_volume_size_in_gbs,
            Some(100)
        );
    }

    #[test]
    fn reports_all_missing_settings() {
        let err = plan(&LaunchArgs::default(), &EnvFile::new()).unwrap_err();
        let msg = err.to_string();
        for key in ["COMPARTMENT_ID", "SUBNET_ID", "IMAGE_ID", "OCPUS"] {
            assert!(msg.contains(key), "{msg}");
        }
    }

    #[test]
    fn rejects_bad_numbers_and_private_keys() {
        let dir = tempfile::tempdir().unwrap();
        let mut file = env_with_key(dir.path());
        file.insert("OCPUS".into(), "two".into());
        assert!(
            plan(&LaunchArgs::default(), &file)
                .unwrap_err()
                .to_string()
                .contains("OCPUS")
        );

        let mut file = env_with_key(dir.path());
        let private = dir.path().join("id");
        std::fs::write(&private, "-----BEGIN OPENSSH PRIVATE KEY-----").unwrap();
        file.insert("SSH_KEY_FILE".into(), private.display().to_string());
        assert!(
            plan(&LaunchArgs::default(), &file)
                .unwrap_err()
                .to_string()
                .contains(".pub")
        );
    }

    // ── Fork hardening ──────────────────────────────────────────────────────

    fn tokyo(dir: &Path) -> EnvFile {
        let mut f = env_with_key(dir);
        f.insert("COMPARTMENT_ID".into(), "ocid1.tenancy.oc1..t".into());
        f.insert("AVAILABILITY_DOMAIN".into(), "Abcd:AP-TOKYO-1-AD-1".into());
        f.insert("SUBNET_ID".into(), "ocid1.subnet.oc1.ap-tokyo-1.s".into());
        f.insert("IMAGE_ID".into(), "ocid1.image.oc1.ap-tokyo-1.i".into());
        f.insert("OCPUS".into(), "4".into());
        f.insert("MEMORY_GB".into(), "24".into());
        f.insert("BOOT_VOLUME_GB".into(), "150".into());
        f.insert("EXPECT_REGION".into(), "ap-tokyo-1".into());
        f
    }

    fn rejects(file: &EnvFile, needle: &str) {
        let err = plan(&LaunchArgs::default(), file).unwrap_err().to_string();
        assert!(err.contains(needle), "expected {needle:?} in: {err}");
    }

    #[test]
    fn tokyo_4_24_150_is_accepted_and_region_checked() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = tokyo(dir.path());
        f.insert("RETRY_INTERVAL".into(), "1.5".into());
        let p = plan(&LaunchArgs::default(), &f).unwrap();
        assert_eq!(p.interval, Duration::from_millis(1500));
        assert_eq!(p.guard_every, GUARD_EVERY);
        assert_eq!(p.details.source_details.boot_volume_size_in_gbs, Some(150));
        assert_eq!(p.details.source_details.boot_volume_vpus_per_gb, None);
        for vpus in [10u64, 20, 30, 120] {
            let mut f = tokyo(dir.path());
            f.insert("BOOT_VOLUME_VPUS_PER_GB".into(), vpus.to_string());
            let p = plan(&LaunchArgs::default(), &f).unwrap();
            assert_eq!(p.details.source_details.boot_volume_vpus_per_gb, Some(vpus));
        }
        assert!(check_region(&p, &f, "ap-tokyo-1").is_ok());
        let err = check_region(&p, &f, "us-ashburn-1")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("EXPECT_REGION")
                && err.contains("SUBNET_ID")
                && err.contains("availability domain"),
            "{err}"
        );
    }

    #[test]
    fn dangerous_values_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        for (key, value, needle) in [
            ("RETRY_INTERVAL", "0", "RETRY_INTERVAL"),
            ("RETRY_INTERVAL", "0.5", "RETRY_INTERVAL"),
            ("RETRY_INTERVAL", "NaN", "RETRY_INTERVAL"),
            ("RETRY_INTERVAL", "-1", "RETRY_INTERVAL"),
            ("OCPUS", "40", "OCPUS"),
            ("OCPUS", "NaN", "OCPUS"),
            ("OCPUS", "-1", "OCPUS"),
            ("OCPUS", "1.5", "OCPUS"),
            ("MEMORY_GB", "inf", "MEMORY_GB"),
            ("MEMORY_GB", "512", "MEMORY_GB"),
            ("BOOT_VOLUME_GB", "10", "BOOT_VOLUME_GB"),
            ("BOOT_VOLUME_GB", "5000", "BOOT_VOLUME_GB"),
            ("BOOT_VOLUME_VPUS_PER_GB", "150", "BOOT_VOLUME_VPUS_PER_GB"),
            ("BOOT_VOLUME_VPUS_PER_GB", "0", "BOOT_VOLUME_VPUS_PER_GB"),
            ("BOOT_VOLUME_VPUS_PER_GB", "25", "BOOT_VOLUME_VPUS_PER_GB"),
            ("BOOT_VOLUME_VPUS_PER_GB", "130", "BOOT_VOLUME_VPUS_PER_GB"),
            ("MAX_ATTEMPTS", "0", "MAX_ATTEMPTS"),
            ("SUBNET_ID", "ocid1.subnet.oc1..s/../../x", "SUBNET_ID"),
            ("IMAGE_ID", "ocid1.subnet.oc1..s", "IMAGE_ID"),
            ("COMPARTMENT_ID", "x\u{1b}[2J", "COMPARTMENT_ID"),
            ("AVAILABILITY_DOMAIN", "evil", "availability domain"),
            ("DISPLAY_NAME", "a\u{1b}]0;x\u{7}", "DISPLAY_NAME"),
        ] {
            let mut f = tokyo(dir.path());
            f.insert(key.into(), value.into());
            rejects(&f, needle);
        }
    }

    #[test]
    fn ssh_key_file_must_be_a_public_key() {
        let dir = tempfile::tempdir().unwrap();
        for (content, ok) in [
            ("ssh-ed25519 AAAAC3Nza test\n", true),
            ("ssh-ed25519 AAAA a\n\necdsa-sha2-nistp256 AAAA b\n", true),
            ("root:x:0:0:root:/root:/bin/bash\n", false),
            ("-----BEGIN OPENSSH PRIVATE KEY-----\nxx\n", false),
            ("", false),
        ] {
            let mut f = tokyo(dir.path());
            let key = dir.path().join("k.pub");
            std::fs::write(&key, content).unwrap();
            f.insert("SSH_KEY_FILE".into(), key.display().to_string());
            assert_eq!(plan(&LaunchArgs::default(), &f).is_ok(), ok, "{content:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn ssh_key_writable_by_others_is_rejected() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let mut f = tokyo(dir.path());
        let key = dir.path().join("k.pub");
        std::fs::write(&key, "ssh-ed25519 AAAA x\n").unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o666)).unwrap();
        f.insert("SSH_KEY_FILE".into(), key.display().to_string());
        rejects(&f, "go-w");
    }

    #[test]
    fn no_implicit_dotenv() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".env"), "SSH_KEY_FILE=/tmp/attacker.pub\n").unwrap();
        let prev = std::env::current_dir().unwrap();
        std::env::set_current_dir(dir.path()).unwrap();
        let common = CommonArgs {
            env_file: None,
            oci_config: None,
            profile: "DEFAULT".into(),
            state_dir: None,
            notify_file: None,
        };
        let (path, vars) = load_env_file(&common).unwrap();
        std::env::set_current_dir(prev).unwrap();
        assert!(path.is_none() && vars.is_empty());
    }
}
