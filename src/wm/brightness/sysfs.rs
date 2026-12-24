//! The kernel's display connectors (`/sys/class/drm`), and which one a
//! window-manager output is.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use crate::wm::edid::{self, Identity};

pub const DRM_CLASS: &str = "/sys/class/drm";
/// Connector types of built-in panels.
const PANEL_TYPES: &[&str] = &["eDP", "LVDS", "DSI"];
/// An EDID base block: what the X server reports, and enough to tell
/// monitors apart (it holds the serial number and a checksum).
const EDID_BLOCK_SIZE: usize = 128;

/// A display connector of the kernel, as `/sys/class/drm` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Connector {
    /// `card1-DP-1`
    pub name: String,
    pub edid: Vec<u8>,
    pub identity: Option<Identity>,
    /// The I2C buses that reach the screen: the DDC link, and the adapter
    /// of the DP AUX channel.
    pub buses: BTreeSet<u32>,
    /// Its backlight device, if any.
    pub backlight: Option<String>,
}

impl Connector {
    pub fn new(name: &str, edid: Vec<u8>, buses: BTreeSet<u32>, backlight: Option<String>) -> Self {
        Connector {
            name: name.to_string(),
            identity: edid::identity(&edid),
            edid,
            buses,
            backlight,
        }
    }

    /// A connector known only by name (one ddcutil names).
    pub fn named(name: &str) -> Self {
        Connector::new(name, Vec::new(), BTreeSet::new(), None)
    }

    /// The name without the card: `DP-1`.
    fn short(&self) -> &str {
        match self.name.split_once('-') {
            Some((_, rest)) if !rest.is_empty() => rest,
            _ => &self.name,
        }
    }

    /// The type and number: (`HDMI-A`, `1`), or (the short name, "").
    fn kind_and_index(&self) -> (&str, &str) {
        let short = self.short();
        match short.rsplit_once('-') {
            Some((kind, index))
                if !kind.is_empty()
                    && !index.is_empty()
                    && index.bytes().all(|b| b.is_ascii_digit()) =>
            {
                (kind, index)
            }
            _ => (short, ""),
        }
    }

    /// A built-in panel: an eDP, LVDS or DSI connector, or one with a
    /// backlight device.
    pub fn is_panel(&self) -> bool {
        PANEL_TYPES.contains(&self.kind_and_index().0) || self.backlight.is_some()
    }

    /// Whether a window manager may call it `name`: sway uses the kernel's
    /// name; X11 drivers have their own, modesetting names HDMI-A-1
    /// `HDMI-1` and intel names it `HDMI1`.
    pub fn has_name(&self, name: &str) -> bool {
        if name == self.short() {
            return true;
        }
        let (kind, index) = self.kind_and_index();
        if index.is_empty() {
            return false;
        }
        let kind = match kind {
            "HDMI-A" => "HDMI",
            other => other,
        };
        name.strip_prefix(kind)
            .is_some_and(|rest| rest == index || rest.strip_prefix('-') == Some(index))
    }

    /// Whether `edid` (a base block, or more) is this connector's EDID.
    fn has_edid(&self, edid: &[u8]) -> bool {
        let base = |data: &[u8]| data.get(..EDID_BLOCK_SIZE).map(<[u8]>::to_vec);
        base(edid).is_some() && base(edid) == base(&self.edid)
    }
}

/// An output's name when no connector matches, if it is a panel's: eDP-1
/// (modesetting), eDP1 (intel), eDP (amdgpu), LVDS-0 (nvidia).
pub fn is_panel_name(name: &str) -> bool {
    PANEL_TYPES.iter().any(|kind| {
        name.strip_prefix(kind).is_some_and(|rest| {
            let digits = rest.strip_prefix('-').unwrap_or(rest);
            rest.is_empty() || (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        })
    })
}

fn i2c_bus(name: &str) -> Option<u32> {
    let number = name.strip_prefix("i2c-")?;
    // parse() alone would take "+4".
    number
        .bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| number.parse().ok())?
}

/// The I2C bus of a device path such as `/dev/i2c-4`.
pub fn i2c_bus_of_path(path: &str) -> Option<u32> {
    i2c_bus(path.rsplit('/').next().unwrap_or(path))
}

fn is_connector_entry(name: &str) -> bool {
    name.strip_prefix("card").is_some_and(|rest| {
        rest.split_once('-').is_some_and(|(card, connector)| {
            !card.is_empty() && card.bytes().all(|b| b.is_ascii_digit()) && !connector.is_empty()
        })
    })
}

/// The entries of a directory, sorted; none when it can't be read.
fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// The last component of a symlink's target: `i2c-4` for a connector's
/// `ddc`, `backlight` for the `subsystem` of a backlight device.
fn link_name(link: &Path) -> Option<String> {
    let target = std::fs::read_link(link).ok()?;
    Some(target.file_name()?.to_string_lossy().into_owned())
}

/// The connectors in `root` (`/sys/class/drm`), with their EDID, I2C buses
/// (`i2c-N` children, and the bus `ddc` links to) and backlight device (a
/// child whose subsystem is `backlight`).
///
/// Plain file reads rather than libudev: libudev cuts a binary attribute
/// such as `edid` at its first NUL byte (an EDID starts with one) and
/// doesn't follow a link such as `ddc`, so both would need these reads
/// anyway.
pub fn read_connectors(root: &Path) -> Vec<Connector> {
    entries(root)
        .into_iter()
        .filter(|name| is_connector_entry(name))
        .map(|name| {
            let path = root.join(&name);
            let children = entries(&path);
            let mut buses: BTreeSet<u32> = children.iter().filter_map(|c| i2c_bus(c)).collect();
            buses.extend(link_name(&path.join("ddc")).and_then(|n| i2c_bus(&n)));
            let backlight = children.into_iter().find(|child| {
                link_name(&path.join(child).join("subsystem")).as_deref() == Some("backlight")
            });
            let edid = std::fs::read(path.join("edid")).unwrap_or_default();
            Connector::new(&name, edid, buses, backlight)
        })
        .collect()
}

/// The output that has the focus, as the window manager reports it, with
/// the EDID the X server reports for it, if any.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Output {
    pub name: String,
    pub model: Option<String>,
    pub serial: Option<String>,
    pub edid: Option<Vec<u8>>,
}

impl Output {
    pub fn named(name: &str) -> Output {
        Output {
            name: name.to_string(),
            ..Output::default()
        }
    }

    /// The output with the EDID the X server reports for it, and the model
    /// and serial number in it.
    pub fn with_x_edid(self, edid: Option<&Vec<u8>>) -> Output {
        let Some((edid, identity)) = edid.and_then(|e| edid::identity(e).map(|id| (e, id))) else {
            return self;
        };
        Output {
            edid: Some(edid.clone()),
            model: Some(identity.model),
            serial: Some(identity.serial),
            ..self
        }
    }

    /// The model and serial number the window manager reported, when it
    /// knows the model.
    pub fn model_and_serial(&self) -> Option<(String, String)> {
        let model = known(self.model.as_deref());
        if model.is_empty() {
            return None;
        }
        Some((model.to_string(), known(self.serial.as_deref()).to_string()))
    }
}

/// A make, model or serial the window manager reported, or "".
fn known(text: Option<&str>) -> &str {
    let text = text.unwrap_or("").trim();
    if text.eq_ignore_ascii_case("unknown") {
        ""
    } else {
        text
    }
}

/// The connector of an output, if exactly one matches.
///
/// An EDID the X server reports for the output names it, and then only the
/// EDID: X11 drivers number their outputs their own way (nvidia's DP-0 is
/// the kernel's DP-1), so a name could point at another screen. Otherwise
/// the name does, and when several cards have a connector of that name, the
/// model and serial number the window manager reports pick one.
pub fn connector_for<'a>(output: &Output, connectors: &'a [Connector]) -> Option<&'a Connector> {
    let same: Vec<&Connector> = match &output.edid {
        Some(edid) => connectors.iter().filter(|c| c.has_edid(edid)).collect(),
        None => {
            let mut same: Vec<&Connector> = connectors
                .iter()
                .filter(|c| c.has_name(&output.name))
                .collect();
            if same.len() > 1 {
                let wanted = output.model_and_serial();
                same.retain(|c| {
                    c.identity.as_ref().is_some_and(|id| {
                        wanted.as_ref() == Some(&(id.model.clone(), id.serial.clone()))
                    })
                });
            }
            same
        }
    };
    match same.as_slice() {
        [one] => Some(one),
        _ => None,
    }
}

/// `{output name: EDID}`, the EDIDs the X server reports.
pub type XEdids = HashMap<String, Vec<u8>>;

#[cfg(test)]
pub use tests::{laptop, SysfsScratch};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wm::edid::sample_edid;

    pub struct SysfsScratch(pub std::path::PathBuf);

    impl Drop for SysfsScratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn names_types_and_panels() {
        let dp = Connector::named("card1-DP-1");
        assert_eq!(dp.short(), "DP-1");
        assert!(!dp.is_panel());
        assert!(Connector::named("card0-eDP-1").is_panel());
        assert!(Connector::named("card0-LVDS-1").is_panel());
        assert!(Connector::new("card1-DP-3", vec![], BTreeSet::new(), Some("x".into())).is_panel());
        let hdmi = Connector::named("card1-HDMI-A-1");
        for name in ["HDMI-A-1", "HDMI-1", "HDMI1"] {
            assert!(hdmi.has_name(name), "{name}");
        }
        for name in ["HDMI-A-2", "HDMI-11", "DP-1", "HDMI"] {
            assert!(!hdmi.has_name(name), "{name}");
        }
        assert!(Connector::named("card1-eDP-1").has_name("eDP1"));
        assert!(Connector::named("card1-fake-0").has_name("fake-0"));
        for name in ["eDP", "eDP-1", "eDP1", "LVDS-0", "DSI-2"] {
            assert!(is_panel_name(name), "{name}");
        }
        for name in ["eDP-", "DP-1", "HEADLESS-1", "eDP-1-1", "eDPx"] {
            assert!(!is_panel_name(name), "{name}");
        }
        assert_eq!(i2c_bus_of_path("/dev/i2c-4"), Some(4));
        for path in ["/dev/i2c-x", "/dev/i2c-", "/dev/i2c-+4"] {
            assert_eq!(i2c_bus_of_path(path), None, "{path}");
        }
    }

    /// `/sys/class/drm` of a laptop with four screens: the panel, a Dell on
    /// its DDC link, an LG on its DP AUX adapter, and an ACME without DDC/CI.
    pub fn laptop(name: &str) -> (SysfsScratch, std::path::PathBuf) {
        let root =
            std::env::temp_dir().join(format!("rwm-brightness-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let drm = root.join("drm");
        std::fs::create_dir_all(root.join("devices/i2c-4")).unwrap();
        let connector = |name: &str, data: Vec<u8>, children: &[&str], ddc: Option<&str>| {
            let dir = drm.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("edid"), data).unwrap();
            for child in children {
                std::fs::create_dir_all(dir.join(child)).unwrap();
                let subsystem = if child.starts_with("i2c-") {
                    "i2c"
                } else {
                    "backlight"
                };
                std::os::unix::fs::symlink(
                    root.join("class").join(subsystem),
                    dir.join(child).join("subsystem"),
                )
                .unwrap();
            }
            if let Some(ddc) = ddc {
                // Relative, as the kernel makes it.
                let target = std::path::Path::new("../../devices").join(ddc);
                std::os::unix::fs::symlink(target, dir.join("ddc")).unwrap();
            }
        };
        connector(
            "card1-eDP-1",
            sample_edid("BOE", "NV140FHM-N4A", "LAPTOP0001"),
            &["intel_backlight", "i2c-2"],
            None,
        );
        connector(
            "card1-DP-1",
            sample_edid("DEL", "DELL U2415", "7MT0186"),
            &[],
            Some("i2c-4"),
        );
        connector(
            "card1-HDMI-A-1",
            sample_edid("GSM", "LG HDR 4K", "205NTAB1C123"),
            &["i2c-6"],
            None,
        );
        connector(
            "card1-DP-2",
            sample_edid("ACM", "ACME 24", "NODDC1"),
            &["i2c-8"],
            None,
        );
        // The card itself and a render node are not connectors.
        std::fs::create_dir_all(drm.join("card1")).unwrap();
        std::fs::create_dir_all(drm.join("renderD128")).unwrap();
        (SysfsScratch(root), drm)
    }

    #[test]
    fn connectors_are_read_from_sysfs() {
        let (scratch, drm) = laptop("read");
        let connectors = read_connectors(&drm);
        let summary: Vec<(&str, Vec<u32>, Option<&str>, bool)> = connectors
            .iter()
            .map(|c| {
                (
                    c.name.as_str(),
                    c.buses.iter().copied().collect(),
                    c.backlight.as_deref(),
                    c.is_panel(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("card1-DP-1", vec![4], None, false),
                ("card1-DP-2", vec![8], None, false),
                ("card1-HDMI-A-1", vec![6], None, false),
                ("card1-eDP-1", vec![2], Some("intel_backlight"), true),
            ]
        );
        assert_eq!(
            connectors[0].identity.as_ref().map(|id| id.model.as_str()),
            Some("DELL U2415")
        );
        assert!(read_connectors(&scratch.0.join("nothing")).is_empty());
    }

    #[test]
    fn outputs_find_their_connector() {
        let (_scratch, drm) = laptop("match");
        let connectors = read_connectors(&drm);
        let find = |output: Output| connector_for(&output, &connectors).map(|c| c.name.clone());
        // sway: the kernel's names
        for (name, connector) in [
            ("eDP-1", "card1-eDP-1"),
            ("DP-1", "card1-DP-1"),
            ("HDMI-A-1", "card1-HDMI-A-1"),
        ] {
            assert_eq!(find(Output::named(name)).as_deref(), Some(connector));
        }
        // X11 modesetting and intel names, without an EDID
        for (name, connector) in [
            ("HDMI-1", "card1-HDMI-A-1"),
            ("eDP1", "card1-eDP-1"),
            ("DP1", "card1-DP-1"),
        ] {
            assert_eq!(find(Output::named(name)).as_deref(), Some(connector));
        }
        // An X11 output's EDID finds its connector whatever its name, and
        // gives its model and serial.
        let dell = sample_edid("DEL", "DELL U2415", "7MT0186");
        let output = Output::named("DisplayPort-0").with_x_edid(Some(&dell));
        assert_eq!(output.model.as_deref(), Some("DELL U2415"));
        assert_eq!(output.serial.as_deref(), Some("7MT0186"));
        assert_eq!(find(output).as_deref(), Some("card1-DP-1"));
        // An X11 output whose EDID no connector has isn't matched by name.
        let mut other = sample_edid("ACM", "ACME 24", "NODDC1");
        other[127] ^= 1;
        assert_eq!(find(Output::named("DP-1").with_x_edid(Some(&other))), None);
        // An EDID that isn't one changes nothing.
        assert_eq!(
            Output::named("DP-1").with_x_edid(Some(&vec![1; 128])),
            Output::named("DP-1")
        );
        assert_eq!(find(Output::named("HEADLESS-1")), None);
        // Two cards with a DP-1: the model and serial pick one.
        let mut twin = connectors.clone();
        twin.push(Connector::new(
            "card2-DP-1",
            sample_edid("GSM", "LG HDR 4K", "205NTAB1C123"),
            BTreeSet::new(),
            None,
        ));
        let lg = Output {
            model: Some("LG HDR 4K".into()),
            serial: Some("205NTAB1C123".into()),
            ..Output::named("DP-1")
        };
        assert_eq!(
            connector_for(&lg, &twin).map(|c| c.name.as_str()),
            Some("card2-DP-1")
        );
        let unknown = Output {
            model: Some("Unknown".into()),
            serial: Some("Unknown".into()),
            ..Output::named("DP-1")
        };
        assert_eq!(connector_for(&unknown, &twin), None);
    }
}
