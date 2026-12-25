package org.rupdf;

import java.util.ArrayList;
import java.util.List;
import java.util.Map;

/**
 * PKCS#7 / CMS / PAdES digital signature verifier checking digest coverage, cryptographic
 * signatures, and certificate chains against caller-supplied trust anchors.
 */
public class PKCS7Verifier extends NativeHandle {
    public static final int PKCS7VerifierOK = 0;
    public static final int PKCS7VerifierDigestFailure = 1;
    public static final int PKCS7VerifierInvalidSignature = 2;

    /** Verification result for one digital signature field. */
    public static final class SignatureReport {
        public final String fieldName;
        public final String subfilter;
        public final String signerName;
        public final String reason;
        public final String location;
        public final boolean digestMatches;
        public final boolean signatureValid;
        public final List<String> warnings;

        public SignatureReport(
                String fieldName, String subfilter, String signerName, String reason,
                String location, boolean digestMatches, boolean signatureValid, List<String> warnings) {
            this.fieldName = fieldName;
            this.subfilter = subfilter;
            this.signerName = signerName;
            this.reason = reason;
            this.location = location;
            this.digestMatches = digestMatches;
            this.signatureValid = signatureValid;
            this.warnings = warnings;
        }

        public int statusCode() {
            if (!digestMatches) return PKCS7VerifierDigestFailure;
            if (!signatureValid) return PKCS7VerifierInvalidSignature;
            return PKCS7VerifierOK;
        }
    }

    public PKCS7Verifier() {
        super(NativeBridge.pkcs7VerifierNew());
    }

    /** Adds a DER- or PEM-encoded trust-anchor root certificate. */
    public void addTrustedRoot(byte[] certificateBytes) {
        NativeBridge.pkcs7VerifierAddRoot(requireHandle(), certificateBytes);
    }

    /** Verifies every digital signature in {@code doc}. */
    public List<SignatureReport> verifyAll(PDFDocument doc) {
        return verifyField(doc, null);
    }

    /** Verifies a specific signature field (or all fields when {@code fieldName == null}). */
    public List<SignatureReport> verifyField(PDFDocument doc, String fieldName) {
        List<Object> raw = JsonMini.asArray(JsonMini.parse(
                NativeBridge.pkcs7VerifyJson(requireHandle(), doc.requireHandle(), fieldName)));
        List<SignatureReport> out = new ArrayList<>(raw.size());
        for (Object item : raw) {
            Map<String, Object> m = JsonMini.asObject(item);
            List<Object> rawWarn = JsonMini.asArray(m.get("warnings"));
            List<String> warnings = new ArrayList<>(rawWarn.size());
            for (Object w : rawWarn) {
                String s = JsonMini.asString(w);
                if (s != null) warnings.add(s);
            }
            out.add(new SignatureReport(
                    JsonMini.asStringOrEmpty(m.get("field_name")),
                    JsonMini.asStringOrEmpty(m.get("subfilter")),
                    JsonMini.asString(m.get("signer_name")),
                    JsonMini.asString(m.get("reason")),
                    JsonMini.asString(m.get("location")),
                    JsonMini.asBoolean(m.get("digest_matches"), false),
                    JsonMini.asBoolean(m.get("signature_valid"), false),
                    warnings));
        }
        return out;
    }
}
