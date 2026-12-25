package org.rupdf;

import java.util.Map;

/**
 * PKCS#7 / CMS / PAdES digital signer backed by a pure-Rust {@code KeySigner} loaded from a
 * PKCS#12 ({@code .p12} / {@code .pfx}) keystore.
 */
public class PKCS7Signer extends NativeHandle {
    public PKCS7Signer(byte[] pkcs12Bytes, String password) {
        super(NativeBridge.pkcs7SignerFromPkcs12(pkcs12Bytes, password));
    }

    /** Returns the signer certificate's distinguished name. */
    public PKCS7DistinguishedName name() {
        Map<String, Object> m = JsonMini.asObject(JsonMini.parse(NativeBridge.pkcs7SignerNameJson(requireHandle())));
        return new PKCS7DistinguishedName(
                JsonMini.asStringOrEmpty(m.get("common_name")),
                JsonMini.asStringOrEmpty(m.get("subject")),
                JsonMini.asStringOrEmpty(m.get("issuer")),
                JsonMini.asStringOrEmpty(m.get("serial")));
    }
}
