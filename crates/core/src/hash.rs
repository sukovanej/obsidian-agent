/// Hex-encoded BLAKE3 hash of a file's bytes. Used as the file's identity in
/// the sync protocol: two copies with the same hash are the same version.
pub fn content_hash(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}
