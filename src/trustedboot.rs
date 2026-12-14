//! `hub trusted-boot`: Secure Boot with our own keys, then the disk key
//! sealed to the TPM. Run once per step; it works out where the machine is:
//!
//!   1. keys exist but are not in the firmware: reset Secure Boot to Setup
//!      Mode in the firmware, boot, run it again: it enrolls ours with
//!      Microsoft's and the firmware's built-in ones;
//!   2. enrolled: turn Secure Boot on in the firmware;
//!   3. Secure Boot on: it seals the disk key to the TPM (PCR 7), with a PIN
//!      where the machine asks for one. The passphrase stays as the fallback.
//!
//! The declarative half (signed Limine, enrolled config) is
//! modules/trusted-boot.nix in nixos-config.

use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::config::Config;
use crate::util;

#[derive(Deserialize)]
struct SbStatus {
    #[serde(default)]
    setup_mode: bool,
    #[serde(default)]
    secure_boot: bool,
}

/// As yourself: re-runs itself with sudo, with this machine's settings.
pub fn start(cfg: &Config) -> Result<()> {
    let tb = cfg
        .host
        .trusted_boot
        .as_ref()
        .context("this machine has no trusted boot (desu.trustedBoot in nixos-config)")?;
    let exe = std::env::current_exe()?;
    let mut c = Command::new("sudo");
    c.arg(exe).args(["trusted-boot", "--device", &tb.device]);
    if tb.pin {
        c.arg("--pin");
    }
    util::run(&mut c)
}

/// As root.
pub fn run(device: &str, pin: bool) -> Result<()> {
    if !util::is_root() {
        bail!("run `hub trusted-boot` without --device: it asks for sudo itself");
    }
    if !std::path::Path::new("/var/lib/sbctl/keys").is_dir() {
        bail!(
            "no Secure Boot keys yet: switch to the configuration first (the bootloader install makes them)"
        );
    }
    let st: SbStatus = serde_json::from_str(&util::output(
        Command::new("sbctl").args(["status", "--json"]),
    )?)
    .context("parsing `sbctl status --json`")?;
    if !st.secure_boot {
        if st.setup_mode {
            println!(
                "Setup Mode: enrolling our keys with Microsoft's and the firmware's built-in ones."
            );
            util::run(Command::new("sbctl").args([
                "enroll-keys",
                "--microsoft",
                "--firmware-builtin",
            ]))?;
            let _ = Command::new("sbctl").arg("verify").status();
            println!();
            println!(
                "Done. Reboot into the firmware and turn Secure Boot on, then run `hub trusted-boot` again."
            );
        } else {
            println!("Secure Boot is off and the firmware is not in Setup Mode.");
            println!(
                "Reboot into the firmware (systemctl reboot --firmware-setup), reset Secure Boot"
            );
            println!(
                "to Setup Mode (clear/delete the platform keys), boot NixOS and run this again."
            );
        }
        return Ok(());
    }
    println!("Secure Boot is on.");
    let slots = Command::new("systemd-cryptenroll")
        .arg(device)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    if slots.contains("tpm2") {
        println!("The disk key is already sealed to the TPM. To redo it:");
        println!("  sudo systemd-cryptenroll --wipe-slot=tpm2 {device}; hub trusted-boot");
        return Ok(());
    }
    println!(
        "Sealing the disk key to the TPM (PCR 7{}). It asks for the current passphrase.",
        if pin { ", with a PIN" } else { "" }
    );
    let mut c = Command::new("systemd-cryptenroll");
    c.args(["--tpm2-device=auto", "--tpm2-pcrs=7"]);
    if pin {
        c.arg("--tpm2-with-pin=yes");
    }
    util::run(c.arg(device))?;
    println!(
        "Done: the next boot unlocks {}. The passphrase still works.",
        if pin { "with the PIN" } else { "on its own" }
    );
    Ok(())
}
