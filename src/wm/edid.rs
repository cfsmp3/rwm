//! Monitor identities from EDIDs.
//!
//! For the workspace-memory module, a monitor is named by its EDID, read
//! from the RandR output property: manufacturer, product code, serial number
//! and a digest of the whole base block, so that two monitors of the same
//! model are told apart and a monitor keeps its name on another connector.
//! Outputs without an EDID are named after their connector, and monitors with
//! byte-identical EDIDs get the connector appended.
//!
//! The brightness module compares the EDIDs RandR reports with the kernel's
//! connectors, and reads the model name and serial number from them as
//! ddcutil shows them (see [`identity`]).

use std::collections::{HashMap, HashSet};

use x11rb::connection::RequestConnection as _;
use x11rb::errors::ReplyError;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _};

use super::x::XConnection;

const LOG: &str = "workspace-memory";
/// An EDID base block; extension blocks follow it but identify the monitor
/// no better.
const EDID_BLOCK_SIZE: usize = 128;

/// Returns `{output name: identity}` for the named outputs.
pub fn monitor_identities(x: Option<&XConnection>, names: &[String]) -> HashMap<String, String> {
    // As far as it got: a failure part of the way keeps the EDIDs read.
    let mut edids = HashMap::new();
    let result = match x {
        Some(x) => read_edids(x, names, &mut edids),
        None => Err("no X connection".to_string()),
    };
    if let Err(error) = result {
        log::warn!(target: LOG, "cannot read EDIDs, using connector names: {error}");
    }
    let mut identities: HashMap<String, String> = names
        .iter()
        .map(|name| {
            let identity = match edids.get(name) {
                Some(edid) => describe_edid(edid),
                None => format!("output:{name}"),
            };
            (name.clone(), identity)
        })
        .collect();
    let mut seen = HashSet::new();
    let shared: HashSet<String> = identities
        .values()
        .filter(|identity| !seen.insert(identity.as_str()))
        .cloned()
        .collect();
    for (name, identity) in identities.iter_mut() {
        if shared.contains(identity) {
            *identity = format!("{identity}@{name}");
        }
    }
    identities
}

/// The EDID base block of each named output that has one, as RandR reports
/// it without probing the outputs again.
pub fn output_edids(x: &XConnection, names: &[String]) -> Result<HashMap<String, Vec<u8>>, String> {
    let mut edids = HashMap::new();
    read_edids(x, names, &mut edids)?;
    Ok(edids)
}

/// Reads the EDID base block of each named output that has one.
fn read_edids(
    x: &XConnection,
    names: &[String],
    edids: &mut HashMap<String, Vec<u8>>,
) -> Result<(), String> {
    let conn = x.conn();
    let failed = |error: &dyn std::fmt::Display| {
        x.fail(error);
        error.to_string()
    };
    let has_randr = conn
        .extension_information(x11rb::protocol::randr::X11_EXTENSION_NAME)
        .map_err(|e| failed(&e))?
        .is_some();
    if !has_randr {
        return Ok(());
    }
    let atom = conn
        .intern_atom(true, b"EDID")
        .map_err(|e| failed(&e))?
        .reply()
        .map_err(|e| e.to_string())?
        .atom;
    if atom == x11rb::NONE {
        return Ok(());
    }
    let resources = conn
        .randr_get_screen_resources_current(x.root())
        .map_err(|e| failed(&e))?
        .reply()
        .map_err(|e| e.to_string())?;
    // An output can vanish between two requests (an MST hub being
    // unplugged): an X error for one output skips that output only.
    let skip = |error: ReplyError| match error {
        ReplyError::X11Error(error) => {
            log::info!(target: LOG, "skipped an output that went away: {error:?}");
            Ok(())
        }
        ReplyError::ConnectionError(error) => Err(failed(&error)),
    };
    for output in resources.outputs {
        let info = match conn
            .randr_get_output_info(output, resources.config_timestamp)
            .map_err(|e| failed(&e))?
            .reply()
        {
            Ok(info) => info,
            Err(error) => {
                skip(error)?;
                continue;
            }
        };
        let name = String::from_utf8_lossy(&info.name).into_owned();
        if !names.contains(&name) {
            continue;
        }
        let property = conn
            .randr_get_output_property(
                output,
                atom,
                AtomEnum::ANY,
                0,
                (EDID_BLOCK_SIZE / 4) as u32,
                false,
                false,
            )
            .map_err(|e| failed(&e))?
            .reply();
        let property = match property {
            Ok(property) => property,
            Err(error) => {
                skip(error)?;
                continue;
            }
        };
        if property.data.len() >= EDID_BLOCK_SIZE {
            edids.insert(name, property.data[..EDID_BLOCK_SIZE].to_vec());
        }
    }
    Ok(())
}

/// The three-letter manufacturer ID of an EDID base block.
fn manufacturer(edid: &[u8]) -> String {
    let code = u16::from_be_bytes([edid[8], edid[9]]);
    [10, 5, 0]
        .iter()
        .map(|shift| char::from(((code >> shift) & 0x1F) as u8 + b'A' - 1))
        .collect()
}

/// A readable, unique identity: manufacturer, product, serial and a digest.
pub fn describe_edid(edid: &[u8]) -> String {
    let vendor = manufacturer(edid);
    let product = u16::from_le_bytes([edid[10], edid[11]]);
    let serial = u32::from_le_bytes([edid[12], edid[13], edid[14], edid[15]]);
    let digest: String = sha1(edid)[..4]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{vendor}-{product:04X}-{serial:08X}-{digest}")
}

/// What an EDID tells of its monitor: the manufacturer ID, and the model
/// name and serial number of its text descriptors ("" when absent), as
/// ddcutil shows them on its `Monitor:` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub maker: String,
    pub model: String,
    pub serial: String,
}

const EDID_HEADER: [u8; 8] = [0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0];
/// Display descriptor tags: the monitor name and the serial number text.
const NAME_TAG: u8 = 0xFC;
const SERIAL_TAG: u8 = 0xFF;

/// The [`Identity`] in an EDID; `None` unless it starts with a base block.
pub fn identity(edid: &[u8]) -> Option<Identity> {
    if edid.len() < EDID_BLOCK_SIZE || edid[..8] != EDID_HEADER {
        return None;
    }
    let mut model = None;
    let mut serial = None;
    for offset in [54, 72, 90, 108] {
        let block = &edid[offset..offset + 18];
        if block[..3] != [0, 0, 0] {
            continue;
        }
        let slot = match block[3] {
            NAME_TAG => &mut model,
            SERIAL_TAG => &mut serial,
            _ => continue,
        };
        if slot.is_none() {
            // Latin-1, up to the first newline.
            let text = block[5..]
                .split(|&byte| byte == b'\n')
                .next()
                .unwrap_or(&[]);
            let text: String = text.iter().map(|&byte| char::from(byte)).collect();
            *slot = Some(text.trim().to_string());
        }
    }
    Some(Identity {
        maker: manufacturer(edid),
        model: model.unwrap_or_default(),
        serial: serial.unwrap_or_default(),
    })
}

/// SHA-1, for the EDID digest only (not for anything security related).
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut state: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let mut message = data.to_vec();
    let bit_length = (data.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_length.to_be_bytes());
    for block in message.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, word) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = state;
        for (i, word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let next = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = next;
        }
        for (slot, value) in state.iter_mut().zip([a, b, c, d, e]) {
            *slot = slot.wrapping_add(value);
        }
    }
    let mut digest = [0u8; 20];
    for (chunk, word) in digest.chunks_exact_mut(4).zip(state) {
        chunk.copy_from_slice(&word.to_be_bytes());
    }
    digest
}

/// A base block with the manufacturer, model and serial descriptors.
#[cfg(test)]
pub(crate) fn sample_edid(maker: &str, model: &str, serial: &str) -> Vec<u8> {
    let mut edid = vec![0u8; 128];
    edid[..8].copy_from_slice(&EDID_HEADER);
    let code = maker.bytes().fold(0u16, |code, letter| {
        code << 5 | u16::from(letter - b'A' + 1)
    });
    edid[8..10].copy_from_slice(&code.to_be_bytes());
    for (offset, tag, text) in [(72, NAME_TAG, model), (90, SERIAL_TAG, serial)] {
        edid[offset + 3] = tag;
        let mut field = format!("{text}\n").into_bytes();
        field.resize(13, b' ');
        edid[offset + 5..offset + 18].copy_from_slice(&field[..13]);
    }
    edid
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn sha1_matches_known_digests() {
        assert_eq!(hex(&sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(
            hex(&sha1(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            hex(&sha1(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
    }

    #[test]
    fn edids_are_described_like_the_python_helper() {
        let mut edid = vec![0u8; 128];
        edid[..8].copy_from_slice(&[0, 255, 255, 255, 255, 255, 255, 0]);
        // "DEL", product 0xA0B1, serial 0x01020304
        edid[8..10].copy_from_slice(&[0x10, 0xAC]);
        edid[10..12].copy_from_slice(&[0xB1, 0xA0]);
        edid[12..16].copy_from_slice(&[0x04, 0x03, 0x02, 0x01]);
        let digest = &hex(&sha1(&edid))[..8];
        assert_eq!(describe_edid(&edid), format!("DEL-A0B1-01020304-{digest}"));
    }

    #[test]
    fn identities_come_from_the_text_descriptors() {
        let edid = sample_edid("DEL", "DELL U2415", "7MT0186");
        assert_eq!(
            identity(&edid),
            Some(Identity {
                maker: "DEL".into(),
                model: "DELL U2415".into(),
                serial: "7MT0186".into()
            })
        );
        // Extension blocks change nothing; a short or headerless EDID gives
        // nothing.
        let mut long = edid.clone();
        long.extend_from_slice(&[0x02; 128]);
        assert_eq!(identity(&long), identity(&edid));
        assert_eq!(identity(&edid[..127]), None);
        assert_eq!(identity(&[0u8; 128]), None);
        // Without descriptors the model and serial are empty.
        let mut bare = vec![0u8; 128];
        bare[..8].copy_from_slice(&EDID_HEADER);
        bare[8..10].copy_from_slice(&[0x10, 0xAC]);
        let bare = identity(&bare).unwrap();
        assert_eq!((bare.maker.as_str(), bare.model.as_str()), ("DEL", ""));
    }

    #[test]
    fn connector_names_stand_in_without_x() {
        let names = vec!["DP-1".to_string(), "HDMI-1".to_string()];
        let identities = monitor_identities(None, &names);
        assert_eq!(identities["DP-1"], "output:DP-1");
        assert_eq!(identities["HDMI-1"], "output:HDMI-1");
    }
}
