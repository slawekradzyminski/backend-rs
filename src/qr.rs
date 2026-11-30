//! `QrService.generateQrPng`: `ZXing`'s `QRCodeWriter` at 400 × 400 (rxing is a port of it, so the
//! module matrix is the same), written as a 1-bit greyscale PNG by the backend's own encoder:
//! one IDAT chunk deflated by `java.util.zip.DeflaterOutputStream` (zlib, default level), white
//! pixels as 1. Linked against zlib, the bytes equal the Java image's.
//!
//! ASCII text is encoded without a character-set hint (ISO-8859-1 byte mode); anything else as
//! UTF-8 with an ECI header.

use std::collections::HashMap;
use std::io::Write;

use rxing::qrcode::QRCodeWriter;
use rxing::{BarcodeFormat, EncodeHintType, EncodeHintValue, EncodeHints, Writer};

pub(crate) const SIZE: i32 = 400;
const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];

/// Why no image was produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum QrError {
    /// `ZXing`'s `Data too big` (`QrTextTooLongException`).
    TooLong,
    Other(String),
}

fn chunk(png: &mut Vec<u8>, kind: [u8; 4], data: &[u8]) {
    png.extend_from_slice(&u32::try_from(data.len()).unwrap_or(u32::MAX).to_be_bytes());
    png.extend_from_slice(&kind);
    png.extend_from_slice(data);
    let mut crc = crc32fast::Hasher::new();
    crc.update(&kind);
    crc.update(data);
    png.extend_from_slice(&crc.finalize().to_be_bytes());
}

/// The PNG of `text`.
pub(crate) fn png(text: &str) -> Result<Vec<u8>, QrError> {
    let mut hints = HashMap::new();
    if !text.is_ascii() {
        hints.insert(
            EncodeHintType::CHARACTER_SET,
            EncodeHintValue::CharacterSet("UTF-8".into()),
        );
    }
    let hints: EncodeHints = hints.into();
    let matrix = QRCodeWriter
        .encode_with_hints(text, &BarcodeFormat::QR_CODE, SIZE, SIZE, &hints)
        .map_err(|error| {
            let message = error.to_string();
            if message.to_ascii_lowercase().contains("data too big") {
                QrError::TooLong
            } else {
                QrError::Other(message)
            }
        })?;
    let width = matrix.getWidth();
    let height = matrix.getHeight();
    let mut png = PNG_SIGNATURE.to_vec();
    let mut header = Vec::with_capacity(13);
    header.extend_from_slice(&width.to_be_bytes());
    header.extend_from_slice(&height.to_be_bytes());
    // Bit depth 1, greyscale, deflate, no filter method, no interlace.
    header.extend_from_slice(&[1, 0, 0, 0, 0]);
    chunk(&mut png, *b"IHDR", &header);
    let row_bytes = usize::try_from(width.div_ceil(8)).unwrap_or(0);
    let mut deflater = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(6));
    let mut row = vec![0u8; row_bytes + 1];
    for y in 0..height {
        row.fill(0);
        for x in 0..width {
            if !matrix.get(x, y) {
                let x = usize::try_from(x).unwrap_or(0);
                row[1 + x / 8] |= 0x80 >> (x % 8);
            }
        }
        deflater
            .write_all(&row)
            .map_err(|error| QrError::Other(error.to_string()))?;
    }
    let pixels = deflater
        .finish()
        .map_err(|error| QrError::Other(error.to_string()))?;
    chunk(&mut png, *b"IDAT", &pixels);
    chunk(&mut png, *b"IEND", &[]);
    Ok(png)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn digest(bytes: &[u8]) -> String {
        crate::ratelimit::hex(&Sha256::digest(bytes))
    }

    #[test]
    fn images_are_the_java_images() {
        // SHA-256 of the PNGs `POST /api/v1/qr/create` returned on the v3.25.2 image.
        let long = "x".repeat(300);
        let samples = [
            (
                "hello",
                "7e0f2fd86f06cd6a872283035eb29dad4b8d5832a4668f269811f8062e774ef8",
            ),
            (
                "https://example.com/a?b=c",
                "d5815521f596713262c027a157b4fa18e8fbaea46e9086b529139758a27a5f96",
            ),
            (
                "HELLO WORLD 123",
                "6a972cb15ccfdf5e48ff4b19116e526d7962d983aa5ce3d87044100aa97f7e67",
            ),
            (
                "0123456789",
                "0ef92d4f9bdcee17213901579aea95f7dc8e4c15ce3d3712413f42f6a622a840",
            ),
            (
                "otpauth://totp/Awesome%20Testing:client?period=30&digits=6&secret=2E7SPMJI3GPZ5PZR6XPBFFIJIT2AUIDT&issuer=Awesome%20Testing&algorithm=SHA1",
                "d171af74bdd8ec474a63481a3306f988b18b10bcdc7e2e70e1aa6d853e8fdde5",
            ),
            (
                "zażółć gęślą jaźń 😀",
                "4bc2d0789bfc5680dd48efc24ec904144c2bf63086f2bdd57852e27342b8e80f",
            ),
            (
                long.as_str(),
                "0ecbc4b93712dc5f0335e9185dac9c4ded420079551beb40a843bc1d5946c03b",
            ),
            (
                "otpauth://totp/Awesome%20Testing:userabcdefghijkl?period=30&digits=6&secret=ABCDEFGHIJKLMNOPQRSTUVWXYZ234567&issuer=Awesome%20Testing&algorithm=SHA1",
                "fd7a7ea97b5a0bb5594b6897acd56245028a38d235e7486c32eaef9dffa6b15b",
            ),
            (
                "a",
                "67819d73382dc76e13ffeef25ebe431effa807cda48ab81a69b149431e4e400f",
            ),
            (
                "Hello, World! 1234567890 abcdefghijklmnopqrstuvwxyz",
                "272e1b1be31a07a0400efe3f34cd7205a170000898619bb6cc49d7a3314633fb",
            ),
        ];
        for (text, expected) in samples {
            let png = png(text).unwrap();
            assert_eq!(&png[..8], &PNG_SIGNATURE);
            assert_eq!(digest(&png), expected, "{text}");
        }
        assert_eq!(png(&"x".repeat(3000)), Err(QrError::TooLong));
    }
}
