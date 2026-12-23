use aes::cipher::Array;
use aes::cipher::BlockModeEncrypt;
use aes::cipher::KeyIvInit;
use inout::block_padding::Pkcs7;

pub(crate) fn encrypt_cbc(data: &[u8], key: &[u8], iv: &[u8]) -> Result<Vec<u8>, String> {
	let key: &Array<u8, _> = key.try_into().map_err(|_| "Invalid CBC key length")?;
	let iv: &Array<u8, _> = iv.try_into().map_err(|_| "Invalid CBC IV length")?;

	let cipher = cbc::Encryptor::<aes::Aes128>::new(key, iv);

	let pad_len = 16 - (data.len() % 16);
	let mut buffer = vec![0u8; data.len() + pad_len];
	buffer[..data.len()].copy_from_slice(data);

	let ct = cipher
		.encrypt_padded::<Pkcs7>(&mut buffer, data.len())
		.map_err(|_| "Buffer too small for CBC encryption")?;
	Ok(ct.to_vec())
}
