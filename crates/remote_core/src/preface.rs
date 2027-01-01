use crate::error::RemoteCoreError;
use crate::protocol::REMOTE_PROTOCOL_MAJOR;

pub const PREFACE_MAGIC: [u8; 4] = *b"NMDR";
pub const PREFACE_LEN: usize = 7;

const PROLOGUE_CHANNEL: &[u8] = b"NiuMaDev remote v3";
const PROLOGUE_PAIRING: &[u8] = b"NiuMaDev pair v3";
const PROLOGUE_DIRECT_PAIRING: &[u8] = b"NiuMaDev direct-pair v3";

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

/// 7-byte cleartext header exchanged before Noise handshake messages to negotiate major version.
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

/// Negotiates a client preface offer on the host and returns the answer preface.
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

/// Binds both cleartext preface frames into the Noise prologue to detect downgrade tampering.
pub fn build_noise_prologue(
    ty: PrefaceType,
    offer: &[u8; PREFACE_LEN],
    answer: &[u8; PREFACE_LEN],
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

    let mut prologue = Vec::with_capacity(label.len() + PREFACE_LEN * 2);
    prologue.extend_from_slice(label);
    prologue.extend_from_slice(offer);
    prologue.extend_from_slice(answer);

    Ok(prologue)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preface_encode_decode_and_negotiation() {
        let offer = Preface::channel_offer();
        let bytes = offer.encode();
        let parsed = Preface::decode(&bytes).unwrap();
        assert_eq!(parsed, offer);
        let answer = negotiate_preface(parsed).unwrap();
        assert_eq!(answer.major, 3);
        assert_eq!(answer.ty, PrefaceType::Channel);
        let prologue =
            build_noise_prologue(PrefaceType::Channel, &bytes, &answer.encode()).unwrap();
        assert!(prologue.starts_with(b"NiuMaDev remote v3"));
        assert_eq!(prologue.len(), b"NiuMaDev remote v3".len() + 14);
    }

    #[test]
    fn preface_rejects_v2_offer() {
        let v2_offer = Preface {
            ty: PrefaceType::Channel,
            major: 2,
            min_major: 2,
        };

        assert!(matches!(
            negotiate_preface(v2_offer),
            Err(RemoteCoreError::VersionMismatch {
                offered_min: 2,
                offered_max: 2,
                supported: 3
            })
        ));
    }
}
