//! The subcommands.

use anyhow::Result;
use oci_arm_catcher_core::{A1_FLEX, Api as _, Client, Error, Outcome, catcher, clean, is_ocid};
use oci_arm_catcher_core::{DEFAULT_PROFILE, Profile};

use crate::args::{Args, Command, CommonArgs, DiscoverArgs, LaunchArgs};
use crate::exit::UsageError;
use crate::files::{self, Kind};
use crate::notify::Notifier;
use crate::settings::{self, EnvFile};
use crate::state::State;
use crate::ui::{self, Console};

pub fn run(args: &Args) -> Result<()> {
    let (env_path, env_file) = settings::load_env_file(&args.common)?;
    let env_path = env_path.as_deref();
    match &args.command {
        None => catch(&args.launch, &args.common, &env_file, env_path),
        Some(Command::Run(launch)) => {
            catch(&launch.or(&args.launch), &args.common, &env_file, env_path)
        }
        Some(Command::Check) => check(&args.launch, &args.common, &env_file),
        Some(Command::Discover(discover)) => self::discover(discover, &args.common, &env_file),
        Some(Command::NotifyTest) => notify_test(&args.common),
    }
}

fn client(common: &CommonArgs) -> Result<Client> {
    let path = match &common.oci_config {
        Some(path) => path.clone(),
        None => Profile::default_path()
            .ok_or_else(|| UsageError::new("cannot find your home directory; pass --oci-config"))?,
    };
    // Fork: the config names the key file, and the key signs for the whole tenancy.
    files::check(&path, "OCI config", Kind::Secret)?;
    let profile = Profile::load(&path, &common.profile).map_err(usage_if_local)?;
    files::check(&profile.key_file, "OCI API key", Kind::Secret)?;
    oci_arm_catcher_core::connect(&profile).map_err(usage_if_local)
}

/// A broken config file or key is the user's to fix, like a bad flag.
fn usage_if_local(error: Error) -> anyhow::Error {
    match error {
        Error::Config { .. } | Error::Key { .. } | Error::Insecure(_) => {
            UsageError::new(error.to_string()).into()
        }
        other => other.into(),
    }
}

fn catch(
    launch: &LaunchArgs,
    common: &CommonArgs,
    env_file: &EnvFile,
    env_path: Option<&std::path::Path>,
) -> Result<()> {
    // Service mode: DONE / STOPPED / lock. Checked before anything talks to OCI.
    let state = match &common.state_dir {
        Some(dir) => match State::open(dir)? {
            Some(state) => Some(state),
            None => return Ok(()), // DONE: the instance exists, nothing to do
        },
        None => None,
    };
    let notifier = match &common.notify_file {
        Some(path) => Notifier::load(path)?,
        None => Notifier::none(),
    };
    let fail = |error: anyhow::Error| -> anyhow::Error {
        if let Some(state) = &state {
            state.stopped(&error.to_string());
        }
        notifier.send(&format!(
            "STOPPED, needs attention: {}",
            clean(&error.to_string(), 600)
        ));
        error
    };

    let plan = settings::plan(launch, env_file).map_err(fail)?;
    let client = client(common).map_err(fail)?;
    settings::check_region(&plan, env_file, client.region()).map_err(fail)?;

    println!(
        "{}",
        ui::dim(&format!(
            "=== oci-arm-catcher {} ===",
            env!("CARGO_PKG_VERSION")
        ))
    );
    if let Some(path) = env_path {
        println!("{}", ui::dim(&format!("Settings: {}", path.display())));
    }
    if common.profile != DEFAULT_PROFILE {
        println!("{}", ui::dim(&format!("Profile: {}", common.profile)));
    }
    let d = &plan.details;
    println!(
        "Region: {}  |  {A1_FLEX}  |  OCPU: {}  |  RAM: {} GB",
        client.region(),
        d.shape_config.ocpus,
        d.shape_config.memory_in_gbs
    );
    if let Some(gb) = d.source_details.boot_volume_size_in_gbs {
        println!(
            "Boot volume: {gb} GB, {}",
            vpus_label(d.source_details.boot_volume_vpus_per_gb)
        );
    }
    let ads = format!(
        "Availability domain{}: {}",
        if plan.availability_domains.len() > 1 {
            "s (rotating)"
        } else {
            ""
        },
        plan.availability_domains.join(", ")
    );
    println!("{}", ui::dim(&ads));
    // Best effort: a policy that hides region subscriptions must not stop the hunt.
    if let Ok(Some(home)) = client.home_region()
        && home != client.region()
    {
        println!("{}", ui::yellow(&not_home_region(client.region(), &home)));
    }
    println!(
        "{}\n",
        ui::dim(&format!(
            "Retry interval: {}s (auto back-off on 429; duplicate guard every {}s and after unclear results)",
            plan.interval.as_secs_f64(),
            plan.guard_every.as_secs()
        ))
    );

    match catcher::run(&client, &plan, &mut Console::new(plan.interval)) {
        Ok(outcome) => {
            let instance = outcome.instance();
            let id = clean(&instance.id, 255);
            let message = match &outcome {
                Outcome::Launched(_) => format!("SUCCESS! Instance created: {id}"),
                Outcome::AlreadyExists(_) => format!(
                    "A live {A1_FLEX} instance already exists, nothing launched: {id} ({})",
                    clean(instance.lifecycle_state.as_deref().unwrap_or("?"), 32)
                ),
            };
            if let Some(state) = &state {
                state.done(&id)?;
            }
            println!("\n{}", ui::green(&format!("✓ {message}")));
            if let Some(lifecycle) = &instance.lifecycle_state {
                println!("State: {}", clean(lifecycle, 32));
            }
            if is_ocid(&instance.id, "instance") {
                println!(
                    "Console: https://cloud.oracle.com/compute/instances/{id}?region={}",
                    client.region()
                );
            }
            notifier.send(&message);
            Ok(())
        }
        Err(error) => Err(fail(match hint_for(&error) {
            Some(hint) => anyhow::anyhow!("{error}\n\nhint: {hint}"),
            None => error.into(),
        })),
    }
}

/// A next step for the errors people actually hit.
fn hint_for(error: &Error) -> Option<&'static str> {
    let Error::Api(api) = error else {
        return None;
    };
    Some(match (api.status, api.code.as_str()) {
        (_, "LimitExceeded") => {
            "You are over your A1 allowance (Always Free: 2 OCPU / 12 GB in total). \
             Lower OCPUS / MEMORY_GB or remove existing A1 instances. (Pay-as-you-go \
             accounts reportedly keep 4 OCPU / 24 GB; check your limits and billing.)"
        }
        (401, _) => {
            "Authentication failed. Make sure the key's fingerprint in ~/.oci/config matches \
             the API key uploaded in the console, and that `region` is a region your tenancy \
             is subscribed to (normally your home region) — OCI answers 401 for any other."
        }
        (404, _) => {
            "An OCID was not found or you lack access. Check that COMPARTMENT_ID, SUBNET_ID and \
             IMAGE_ID are from the same region as your profile."
        }
        _ => return None,
    })
}

fn check(launch: &LaunchArgs, common: &CommonArgs, env_file: &EnvFile) -> Result<()> {
    // Settings first: a bad value is reported before anything talks to OCI.
    let plan = match common.env_file {
        Some(_) => Some(settings::plan(launch, env_file)?),
        None => None,
    };
    // client() already refuses a config or key that is not chmod 600.
    let client = client(common)?;
    if let Some(path) = &common.notify_file {
        Notifier::load(path)?;
        println!("OK: notify file {} is valid and chmod 600", path.display());
    }
    let ads = client
        .availability_domains()
        .map_err(|error| match &error {
            Error::Api(api) if api.status == 401 => {
                anyhow::anyhow!("{error}\n\nhint: {}", hint_for(&error).unwrap_or_default())
            }
            _ => anyhow::Error::from(error).context("signed request to OCI failed"),
        })?;
    println!(
        "OK: authenticated to {} as tenancy {}",
        client.region(),
        client.tenancy()
    );
    match client.home_region().ok().flatten() {
        Some(home) if home == client.region() => {
            println!("  home region: {home} (Always Free applies here)")
        }
        Some(home) => println!("{}", ui::yellow(&not_home_region(client.region(), &home))),
        None => {}
    }
    for ad in ads {
        println!("  availability domain: {}", clean(&ad.name, 80));
    }
    // Fork: with a settings file, validate the full launch plan and run the duplicate guard.
    // Read-only: nothing is launched.
    if let Some(plan) = plan {
        settings::check_region(&plan, env_file, client.region())?;
        let d = &plan.details;
        println!(
            "OK: settings valid: {A1_FLEX} {} OCPU / {} GB / boot {} GB ({}), retry every {}s, AD {}",
            d.shape_config.ocpus,
            d.shape_config.memory_in_gbs,
            d.source_details
                .boot_volume_size_in_gbs
                .map_or("default".to_owned(), |g| g.to_string()),
            vpus_label(d.source_details.boot_volume_vpus_per_gb),
            plan.interval.as_secs_f64(),
            plan.availability_domains.join(",")
        );
        use oci_arm_catcher_core::catcher::Launcher as _;
        match client.existing_a1(&d.compartment_id)? {
            Some(i) => println!(
                "{}",
                ui::yellow(&format!(
                    "NOTE: a live {A1_FLEX} instance already exists ({} {}); a run would launch nothing",
                    clean(&i.id, 255),
                    clean(i.lifecycle_state.as_deref().unwrap_or("?"), 32)
                ))
            ),
            None => {
                println!("OK: no live {A1_FLEX} instance yet; a run would launch the first one")
            }
        }
    }
    if let Some(dir) = &common.state_dir {
        for marker in ["DONE", "STOPPED"] {
            if dir.join(marker).exists() {
                println!(
                    "{}",
                    ui::yellow(&format!("NOTE: {} exists", dir.join(marker).display()))
                );
            }
        }
    }
    Ok(())
}

fn notify_test(common: &CommonArgs) -> Result<()> {
    let Some(path) = &common.notify_file else {
        return Err(UsageError::new("pass --notify-file").into());
    };
    let notifier = Notifier::load(path)?;
    if !notifier.is_configured() {
        return Err(UsageError::new(format!("{} configures no channel", path.display())).into());
    }
    let failed = notifier.send("test notification - if you can read this, alerts will reach you");
    if failed.is_empty() {
        println!("OK: test notification sent");
        Ok(())
    } else {
        anyhow::bail!("failed: {}", failed.join(", "))
    }
}

/// `120 VPUs/GB (Ultra High Performance)`.
fn vpus_label(vpus: Option<u64>) -> String {
    match vpus {
        None | Some(10) => "10 VPUs/GB (Balanced)".to_owned(),
        Some(20) => "20 VPUs/GB (Higher Performance)".to_owned(),
        Some(v) => format!("{v} VPUs/GB (Ultra High Performance, billed above 10)"),
    }
}

/// Always Free instances can only be created in the tenancy's home region.
fn not_home_region(region: &str, home: &str) -> String {
    format!(
        "warning: {region} is not your home region ({home}). Always Free instances can only be \
         created in the home region; set region={home} in ~/.oci/config or pick another --profile."
    )
}

fn discover(args: &DiscoverArgs, common: &CommonArgs, env_file: &EnvFile) -> Result<()> {
    let client = client(common)?;
    let compartment = args
        .compartment_id
        .clone()
        .or_else(|| env_file.get("COMPARTMENT_ID").cloned())
        .unwrap_or_else(|| client.tenancy().to_owned());

    println!(
        "# Region: {} — paste what you need into .env\n",
        client.region()
    );
    // Fork hardening: everything below comes from the API and is meant to be pasted into a
    // settings file. Only well-formed OCIDs / AD names are printed as values; names go into
    // comments with control characters, quotes and '#' removed, so a crafted subnet or image
    // name cannot add lines (e.g. a second SSH_KEY_FILE=) to the output.
    if !(is_ocid(&compartment, "tenancy") || is_ocid(&compartment, "compartment")) {
        return Err(UsageError::new("COMPARTMENT_ID is not a tenancy/compartment OCID").into());
    }
    println!("COMPARTMENT_ID=\"{compartment}\"");

    let ads = client.availability_domains()?;
    let names: Vec<_> = ads
        .iter()
        .map(|ad| ad.name.as_str())
        .filter(|n| settings::is_availability_domain(n))
        .collect();
    if names.len() > 1 {
        println!("AVAILABILITY_DOMAINS=\"{}\"", names.join(","));
    } else if let Some(ad) = names.first() {
        println!("AVAILABILITY_DOMAIN=\"{ad}\"");
    }

    let subnets = client.subnets(&compartment)?;
    let public: Vec<_> = subnets
        .iter()
        .filter(|s| s.prohibit_public_ip_on_vnic != Some(true) && is_ocid(&s.id, "subnet"))
        .collect();
    match public.as_slice() {
        [] => println!(
            "# No public subnet in this compartment. Create a VCN with the console's \
             \"VCN Wizard\" (Internet connectivity), then run discover again."
        ),
        [only] => println!("SUBNET_ID=\"{}\"", only.id),
        many => {
            println!("# Public subnets (pick one):");
            for (i, s) in many.iter().enumerate() {
                let line = format!("SUBNET_ID=\"{}\"", s.id);
                let name = comment(s.display_name.as_deref().unwrap_or(""));
                let cidr = comment(s.cidr_block.as_deref().unwrap_or(""));
                if i == 0 {
                    println!("{line}  # {name} {cidr}");
                } else {
                    println!("# {line}  # {name} {cidr}");
                }
            }
        }
    }

    let images = client.a1_images(&compartment, &args.os)?;
    match images.iter().find(|i| is_ocid(&i.id, "image")) {
        Some(image) => println!(
            "IMAGE_ID=\"{}\"  # {}",
            image.id,
            comment(image.display_name.as_deref().unwrap_or(&args.os))
        ),
        None => println!(
            "# No A1 image found for \"{}\"; try --os \"Oracle Linux\"",
            comment(&args.os)
        ),
    }

    for key in ["id_ed25519.pub", "id_rsa.pub"] {
        let path = oci_arm_catcher_core::expand_home(&format!("~/.ssh/{key}"));
        if path.is_file() {
            // $HOME keeps the line portable; .env parsing expands it.
            println!("SSH_KEY_FILE=\"$HOME/.ssh/{key}\"");
            break;
        }
    }
    println!("EXPECT_REGION=\"{}\"", client.region());
    println!(
        "# OCPUS / MEMORY_GB / BOOT_VOLUME_GB: set what your account allows (max 4 / 24 / 200)."
    );
    Ok(())
}

/// Text that is safe inside a `# comment` of a KEY=value file.
fn comment(text: &str) -> String {
    clean(text, 80).replace(['"', '\'', '#', '`', '$', '\\'], "")
}
