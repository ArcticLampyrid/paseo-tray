//! Pairing offers (`paseo daemon pair --json`) and their QR code.

use crate::cli::{Cli, ReportedError};
use anyhow::{bail, Context, Result};
use qrcode::{Color, QrCode};
use serde::Deserialize;
use slint::{Rgba8Pixel, SharedPixelBuffer};

pub const RELAY_DOCS_URL: &str = "https://paseo.sh/docs/security";

/// A pairing offer ready to present. The pixel buffer is `Send`; the `Image` wrapping it
/// is built on the UI thread.
pub enum PreparedOffer {
    Ready {
        url: String,
        qr: SharedPixelBuffer<Rgba8Pixel>,
    },
    /// The daemon will not offer pairing until relay is enabled, which edits its config.
    RelayDisabled,
}

#[derive(Deserialize)]
struct RawOffer {
    url: Option<String>,
}

/// Asks the daemon for an offer; `enable_relay` consents to enabling the relay first.
pub fn fetch(cli: &Cli, enable_relay: bool) -> Result<PreparedOffer> {
    let mut args = vec!["daemon", "pair", "--json"];
    if enable_relay {
        args.push("--relay");
    }
    prepare(cli.json::<RawOffer>(&args))
}

fn prepare(reply: Result<RawOffer>) -> Result<PreparedOffer> {
    match reply {
        // The dialog reads an empty link as no offer.
        Ok(RawOffer { url: Some(url) }) if !url.is_empty() => Ok(PreparedOffer::Ready {
            qr: qr_pixels(&url)?,
            url,
        }),
        Ok(_) => bail!("the daemon returned no pairing link"),
        Err(e) if e.downcast_ref().is_some_and(is_relay_disabled) => {
            Ok(PreparedOffer::RelayDisabled)
        }
        Err(e) => Err(e),
    }
}

fn is_relay_disabled(reported: &ReportedError) -> bool {
    reported.code == "RELAY_DISABLED"
}

const QUIET_ZONE: usize = 4;
const MODULE_PX: usize = 6;

/// Black-on-white QR code with the standard quiet zone, ready to wrap in an `Image`.
fn qr_pixels(text: &str) -> Result<SharedPixelBuffer<Rgba8Pixel>> {
    let code = QrCode::new(text.as_bytes()).context("encoding the pairing link as a QR code")?;
    let modules = code.width();
    let side = (modules + 2 * QUIET_ZONE) * MODULE_PX;
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(side as u32, side as u32);
    let colors = code.to_colors();
    for (i, pixel) in buffer.make_mut_slice().iter_mut().enumerate() {
        let (mx, my) = ((i % side) / MODULE_PX, (i / side) / MODULE_PX);
        let dark = mx
            .checked_sub(QUIET_ZONE)
            .zip(my.checked_sub(QUIET_ZONE))
            .filter(|&(x, y)| x < modules && y < modules)
            .is_some_and(|(x, y)| colors[y * modules + x] == Color::Dark);
        let v = if dark { 0 } else { 255 };
        *pixel = Rgba8Pixel {
            r: v,
            g: v,
            b: v,
            a: 255,
        };
    }
    Ok(buffer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reported(code: &str) -> anyhow::Error {
        ReportedError {
            command: "daemon pair --json".into(),
            code: code.into(),
            message: "pairing failed".into(),
        }
        .into()
    }

    #[test]
    fn only_a_reported_relay_disabled_code_asks_for_the_relay() {
        assert!(matches!(
            prepare(Err(reported("RELAY_DISABLED"))),
            Ok(PreparedOffer::RelayDisabled)
        ));
        assert!(prepare(Err(reported("DAEMON_UNREACHABLE"))).is_err());
        // Text that merely mentions the code is not paseo reporting it.
        let text = anyhow::anyhow!("`paseo daemon pair --json` failed: RELAY_DISABLED");
        assert!(prepare(Err(text)).is_err());
    }

    #[test]
    fn an_offer_comes_with_its_qr_code() {
        let url = "https://example.com/#offer=abc";
        let Ok(PreparedOffer::Ready { url: shown, qr }) = prepare(Ok(RawOffer {
            url: Some(url.into()),
        })) else {
            panic!("expected an offer");
        };
        assert_eq!(shown, url);
        assert!(qr.width() > 0);
        for url in [None, Some(String::new())] {
            let error = prepare(Ok(RawOffer { url })).err().unwrap();
            assert_eq!(error.to_string(), "the daemon returned no pairing link");
        }
    }

    /// Against v0.22.0's wire format: the flat report on stderr, alone or after the
    /// offline diagnostic, asks for the relay; text that only mentions it is an error.
    #[cfg(unix)]
    #[test]
    fn fetch_reads_what_paseo_writes() {
        use crate::cli::fake::{self, RELAY_OFF};
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let offline = format!(
            "Offline pairing offer. Start with: paseo daemon start --home \"/h\"\n{RELAY_OFF}\n"
        );
        for stderr in [format!("{RELAY_OFF}\n"), offline] {
            let offer = fetch(&fake::cli(dir, 1, "", &stderr), false);
            assert!(
                matches!(offer, Ok(PreparedOffer::RelayDisabled)),
                "{stderr}"
            );
        }
        let plain = fake::cli(dir, 1, "", "Relay is off: RELAY_DISABLED\n");
        assert!(fetch(&plain, false).is_err());

        let url = "https://app.paseo.sh/#offer=abc";
        let ready = fake::cli(
            dir,
            0,
            &format!(r#"{{"relayEnabled":true,"url":"{url}"}}"#),
            "",
        );
        let Ok(PreparedOffer::Ready { url: shown, .. }) = fetch(&ready, true) else {
            panic!("expected an offer");
        };
        assert_eq!(shown, url);
    }

    #[test]
    fn qr_is_square_with_quiet_zone_and_dark_modules() {
        let qr = qr_pixels("https://example.com/#offer=abc").unwrap();
        assert_eq!(qr.width(), qr.height());
        assert_eq!((qr.width() as usize) % MODULE_PX, 0);
        let pixels = qr.as_slice();
        assert_eq!(pixels[0].r, 255, "corner is quiet zone");
        assert!(pixels.iter().any(|p| p.r == 0), "has dark modules");
    }
}
