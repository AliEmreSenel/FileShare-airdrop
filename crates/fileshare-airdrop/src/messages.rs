//! What AirDrop's requests and answers say: binary property lists.

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::io;

/// Our kind of computer, as far as Apple's devices care.
pub const MODEL: &str = "Linux";
/// The largest `/Discover` or `/Ask` taken; the latter carries a preview.
pub const MAX_BODY: usize = 4 << 20;

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Discovered {
    /// Missing when the device doesn't want to be listed.
    pub receiver_computer_name: Option<String>,
    pub receiver_model_name: Option<String>,
    /// JSON. No codecs in it: iPhones then send JPEG and H.264.
    #[serde(skip_serializing_if = "Option::is_none", with = "serde_opt_data")]
    #[serde(default)]
    pub receiver_media_capabilities: Option<Vec<u8>>,
}

mod serde_opt_data {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(v: &Option<Vec<u8>>, s: S) -> Result<S::Ok, S::Error> {
        v.clone().map(plist::Data::new).serialize(s)
    }

    pub fn deserialize<'d, D: Deserializer<'d>>(d: D) -> Result<Option<Vec<u8>>, D::Error> {
        Ok(Option::<plist::Data>::deserialize(d)?.map(Into::into))
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Ask {
    pub sender_computer_name: String,
    pub sender_model_name: String,
    #[serde(rename = "SenderID")]
    pub sender_id: String,
    #[serde(rename = "BundleID")]
    pub bundle_id: String,
    pub convert_media_formats: bool,
    /// Without these two an iPhone says yes, asks nobody, and then drops
    /// the upload.
    #[serde(rename = "TransferID")]
    pub transfer_id: Option<Id>,
    pub transfer_type: Option<TransferType>,
    pub files: Vec<AskFile>,
    /// Links, instead of files.
    pub items: Vec<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Id {
    pub id: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TransferType {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<Empty>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub links: Option<Empty>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Empty {}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct AskFile {
    pub file_name: String,
    pub file_type: String,
    pub file_size: u64,
    /// Where it is in the archive.
    pub file_bom_path: String,
    pub file_is_directory: bool,
    pub should_convert_media_formats: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Answer {
    pub receiver_computer_name: String,
    pub receiver_model_name: String,
}

pub fn encode(message: &impl Serialize) -> Vec<u8> {
    let mut out = Vec::new();
    plist::to_writer_binary(&mut out, message).expect("our own messages encode");
    out
}

pub fn decode<T: DeserializeOwned>(body: &[u8]) -> io::Result<T> {
    let bad = || io::Error::new(io::ErrorKind::InvalidData, "a malformed AirDrop message");
    check(body).ok_or_else(bad)?;
    plist::from_bytes(body).map_err(|_| bad())
}

/// Refuse what the library can't take. Above all lists that are small but unfold
/// into something huge: objects can be shared, and shared ones shared again.
fn check(body: &[u8]) -> Option<()> {
    struct List<'a> {
        body: &'a [u8],
        offset_size: usize,
        ref_size: usize,
        table: usize,
        left: usize,
    }
    impl List<'_> {
        fn number(&self, at: usize, size: usize) -> Option<usize> {
            let bytes = self.body.get(at..at.checked_add(size)?)?;
            bytes.iter().try_fold(0usize, |n, &b| {
                n.checked_mul(256)?.checked_add(usize::from(b))
            })
        }
        fn spend(&mut self, n: usize) -> Option<()> {
            self.left = self.left.checked_sub(n)?;
            Some(())
        }
        fn object(&mut self, index: usize, depth: usize) -> Option<()> {
            self.spend(1)?;
            let entry = index.checked_mul(self.offset_size)?;
            let mut at = self.number(self.table.checked_add(entry)?, self.offset_size)?;
            let marker = *self.body.get(at)?;
            at += 1;
            let mut len = usize::from(marker & 0xf);
            if len == 0xf && marker >> 4 >= 4 {
                let size = 1usize.checked_shl(u32::from(self.body.get(at)? & 0xf))?;
                len = self.number(at + 1, size)?;
                at += 1 + size;
            }
            let children = match marker >> 4 {
                0xa | 0xc => len,
                0xd => len.checked_mul(2)?,
                3 => {
                    // The library panics at dates out of reach.
                    let since = self.body.get(at..at + 8)?.try_into().ok()?;
                    return (f64::from_be_bytes(since).abs() < 1e10).then_some(());
                }
                kind => return self.spend(if kind < 4 { 0 } else { len }),
            };
            if depth == 0 {
                return None;
            }
            for i in 0..children {
                let child = self.number(
                    at.checked_add(i.checked_mul(self.ref_size)?)?,
                    self.ref_size,
                )?;
                self.object(child, depth - 1)?;
            }
            Some(())
        }
    }
    let trailer = body.len().checked_sub(32)?;
    if !body.starts_with(b"bplist00") {
        return None;
    }
    let mut list = List {
        body,
        offset_size: body[trailer + 6].into(),
        ref_size: body[trailer + 7].into(),
        table: 0,
        left: 2 * MAX_BODY,
    };
    list.table = list.number(trailer + 24, 8)?;
    let top = list.number(trailer + 16, 8)?;
    list.object(top, 8)
}

/// The Uniform Type Identifier iPhones decide by where a file goes: photos
/// to Photos, the rest to Files.
pub fn type_of(name: &str, directory: bool) -> &'static str {
    if directory {
        return "public.folder";
    }
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    match ext.as_deref().unwrap_or("") {
        "jpg" | "jpeg" => "public.jpeg",
        "png" => "public.png",
        "gif" => "com.compuserve.gif",
        "heic" => "public.heic",
        "tif" | "tiff" => "public.tiff",
        "webp" => "org.webmproject.webp",
        "mov" => "com.apple.quicktime-movie",
        "mp4" => "public.mpeg-4",
        "m4a" => "com.apple.m4a-audio",
        "mp3" => "public.mp3",
        "wav" => "com.microsoft.waveform-audio",
        "pdf" => "com.adobe.pdf",
        "txt" => "public.plain-text",
        "html" | "htm" => "public.html",
        "vcf" => "public.vcard",
        "ics" => "com.apple.ical.ics",
        "zip" => "public.zip-archive",
        _ => "public.data",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_go_both_ways_and_bombs_dont() {
        let ask = Ask {
            sender_computer_name: "Zoë’s iPhone".into(),
            transfer_id: Some(Id { id: "A".into() }),
            files: vec![AskFile {
                file_name: "a.jpg".into(),
                file_size: 5_000_000_000,
                ..AskFile::default()
            }],
            ..Ask::default()
        };
        let back: Ask = decode(&encode(&ask)).unwrap();
        assert_eq!(back.sender_computer_name, "Zoë’s iPhone");
        assert_eq!(back.files[0].file_size, 5_000_000_000);
        // What we don't know is ignored, what's missing is empty.
        let more = plist::Value::Dictionary(
            [("FileIcon".to_string(), plist::Value::Data(vec![1]))]
                .into_iter()
                .collect(),
        );
        assert!(decode::<Ask>(&encode(&more)).unwrap().files.is_empty());

        // Seven arrays, each holding the next 200 times.
        let mut bomb = b"bplist00".to_vec();
        let mut offsets = Vec::new();
        for i in 0..7u8 {
            offsets.push(bomb.len() as u16);
            bomb.extend([0xaf, 0x10, 200]);
            bomb.extend([i + 1; 200]);
        }
        offsets.push(bomb.len() as u16);
        bomb.push(0x08);
        let table = bomb.len() as u64;
        bomb.extend(offsets.iter().flat_map(|o| o.to_be_bytes()));
        bomb.extend([0, 0, 0, 0, 0, 0, 2, 1]);
        bomb.extend([8u64, 0, table].iter().flat_map(|n| n.to_be_bytes()));
        assert!(check(&bomb).is_none());
        let whole = encode(&ask);
        for cut in 0..60 {
            assert!(decode::<Ask>(&whole[..whole.len() - 1 - cut]).is_err());
        }
        // Nor does damage do more than make it fail, whichever byte it's in.
        for at in 0..whole.len() {
            for new in 0..=255 {
                let mut sent = whole.clone();
                sent[at] = new;
                let _ = decode::<Ask>(&sent);
            }
        }
    }
}
