use crate::error::RemoteCoreError;
use crate::protocol::REMOTE_PROTOCOL_MAJOR;

pub const PREFACE_MAGIC: [u8; 4] = *b"NMDR";
pub const PREFACE_LEN: usize = 7;

const PROLOGUE_CHANNEL: &[u8] = b"NiuMaDev remote v4";
const PROLOGUE_PAIRING: &[u8] = b"NiuMaDev pair v4";
const PROLOGUE_DIRECT_PAIRING: &[u8] = b"NiuMaDev direct-pair v4";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PrefaceType {
    Channel = 0x01,
    Pairing = 0x02,
    DirectPairing = 0x03,
    Rejected = 0xff,
}

impl PrefaceType {
    pub fn from_byte(byte: u8) -> Result<Self, RemoteCoreError> {
        match byte {
            0x01 => Ok(Self::Channel),
            0x02 => Ok(Self::Pairing),
            0x03 => Ok(Self::DirectPairing),
            0xff => Ok(Self::Rejected),
            _ => Err(RemoteCoreError::Malformed("unknown preface kind")),
        }
    }
}

/// 7-byte cleartext header prepended to the first Noise handshake message in v4 (0 extra RTT)
/// or sent standalone as a rejection notice (`PrefaceType::Rejected`) on version mismatch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Preface {
    pub ty: PrefaceType,
    pub major: u8,
    pub min_major: u8,
}

impl Preface {
    pub fn channel_offer() -> Self {
        let major = REMOTE_PROTOCOL_MAJOR as u8;
        Self {
            ty: PrefaceType::Channel,
            major,
            min_major: major,
        }
    }

    pub fn pairing_offer() -> Self {
        let major = REMOTE_PROTOCOL_MAJOR as u8;
        Self {
            ty: PrefaceType::Pairing,
            major,
            min_major: major,
        }
    }

    pub fn direct_pairing_offer() -> Self {
        let major = REMOTE_PROTOCOL_MAJOR as u8;
        Self {
            ty: PrefaceType::DirectPairing,
            major,
            min_major: major,
        }
    }

    pub fn rejected() -> Self {
        let major = REMOTE_PROTOCOL_MAJOR as u8;
        Self {
            ty: PrefaceType::Rejected,
            major,
            min_major: major,
        }
    }

    pub fn encode(self) -> [u8; PREFACE_LEN] {
        [
            PREFACE_MAGIC[0],
            PREFACE_MAGIC[1],
            PREFACE_MAGIC[2],
            PREFACE_MAGIC[3],
            self.ty as u8,
            self.major,
            self.min_major,
        ]
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, RemoteCoreError> {
        if bytes.len() != PREFACE_LEN {
            return Err(RemoteCoreError::Malformed("preface must be 7 bytes"));
        }
        if bytes[..4] != PREFACE_MAGIC {
            return Err(RemoteCoreError::Malformed("invalid preface magic"));
        }

        let ty = PrefaceType::from_byte(bytes[4])?;
        let major = bytes[5];
        let min_major = bytes[6];

        if min_major > major {
            return Err(RemoteCoreError::Malformed("preface min_major > major"));
        }

        Ok(Self {
            ty,
            major,
            min_major,
        })
    }
}

/// Validates a client v4 preface header on the host against [`REMOTE_PROTOCOL_MAJOR`].
pub fn negotiate_preface(offer: Preface) -> Result<Preface, RemoteCoreError> {
    if offer.ty == PrefaceType::Rejected {
        return Err(RemoteCoreError::Malformed("client sent rejected preface"));
    }

    let supported = REMOTE_PROTOCOL_MAJOR as u8;

    if supported < offer.min_major || supported > offer.major {
        return Err(RemoteCoreError::VersionMismatch {
            offered_min: offer.min_major,
            offered_max: offer.major,
            supported,
        });
    }

    Ok(Preface {
        ty: offer.ty,
        major: supported,
        min_major: supported,
    })
}

/// Binds the cleartext v4 preface header into the Noise prologue to detect downgrade tampering.
pub fn build_noise_prologue(
    ty: PrefaceType,
    header: &[u8; PREFACE_LEN],
) -> Result<Vec<u8>, RemoteCoreError> {
    let label = match ty {
        PrefaceType::Channel => PROLOGUE_CHANNEL,
        PrefaceType::Pairing => PROLOGUE_PAIRING,
        PrefaceType::DirectPairing => PROLOGUE_DIRECT_PAIRING,
        PrefaceType::Rejected => {
            return Err(RemoteCoreError::Malformed(
                "cannot build prologue for rejected preface",
            ));
        }
    };

    let mut prologue = Vec::with_capacity(label.len() + PREFACE_LEN);
    prologue.extend_from_slice(label);
    prologue.extend_from_slice(header);

    Ok(prologue)
}

/// Packs the 7-byte v4 preface header and first Noise handshake message into a single binary frame.
pub fn encode_init_packet(header: Preface, noise_msg1: &[u8]) -> Vec<u8> {
    let prefix = header.encode();
    let mut out = Vec::with_capacity(PREFACE_LEN + noise_msg1.len());
    out.extend_from_slice(&prefix);
    out.extend_from_slice(noise_msg1);
    out
}

/// Decodes and validates a combined v4 init frame (`[7-byte Preface][Noise msg1]`).
pub fn decode_init_packet(raw: &[u8]) -> Result<(Preface, &[u8]), RemoteCoreError> {
    if raw.len() < PREFACE_LEN {
        return Err(RemoteCoreError::Malformed(
            "init packet shorter than 7-byte preface header",
        ));
    }

    let offer = Preface::decode(&raw[..PREFACE_LEN])?;
    let validated = negotiate_preface(offer)?;

    Ok((validated, &raw[PREFACE_LEN..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preface_encode_decode_and_init_packet_roundtrip() {
        let offer = Preface::channel_offer();
        let bytes = offer.encode();
        let parsed = Preface::decode(&bytes).unwrap();
        assert_eq!(parsed, offer);
        let validated = negotiate_preface(parsed).unwrap();
        assert_eq!(validated.major, 4);
        assert_eq!(validated.ty, PrefaceType::Channel);

        let prologue = build_noise_prologue(PrefaceType::Channel, &bytes).unwrap();
        assert!(prologue.starts_with(b"NiuMaDev remote v4"));
        assert_eq!(prologue.len(), b"NiuMaDev remote v4".len() + PREFACE_LEN);

        let msg1 = b"noise-msg1-bytes";
        let init_packet = encode_init_packet(offer, msg1);
        let (decoded_pref, decoded_msg1) = decode_init_packet(&init_packet).unwrap();
        assert_eq!(decoded_pref, validated);
        assert_eq!(decoded_msg1, msg1);
    }

    #[test]
    fn preface_rejects_v3_offer() {
        let v3_offer = Preface {
            ty: PrefaceType::Channel,
            major: 3,
            min_major: 3,
        };

        assert!(matches!(
            negotiate_preface(v3_offer),
            Err(RemoteCoreError::VersionMismatch {
                offered_min: 3,
                offered_max: 3,
                supported: 4
            })
        ));
    }
}
