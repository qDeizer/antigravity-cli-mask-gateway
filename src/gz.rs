//! gzip framing identical to Go's `compress/gzip` default writer:
//! header `1f8b 08 00 00000000 00 ff` (no name, MTIME=0, XFL=0, OS=255),
//! deflate payload from the Go-compatible compressor, CRC32 + ISIZE trailer.

pub const GO_GZIP_HEADER: [u8; 10] = [0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0xff];

pub fn gzip_go(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() / 3 + 32);
    out.extend_from_slice(&GO_GZIP_HEADER);
    out.extend_from_slice(&crate::goflate::deflate(data, 6));
    let mut crc = flate2::Crc::new();
    crc.update(data);
    out.extend_from_slice(&crc.sum().to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

pub fn gunzip(data: &[u8]) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(data).read_to_end(&mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn roundtrip() {
        let data = b"{\"project\":\"aicode-consumers\", \"x\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaa\"}".repeat(50);
        let gz = super::gzip_go(&data);
        assert_eq!(&gz[..10], &super::GO_GZIP_HEADER);
        assert_eq!(super::gunzip(&gz).unwrap(), data);
    }
}
