package org.rupdf;

/**
 * X.509 certificate distinguished name parsed from a {@link PKCS7Signer} certificate.
 */
public class PKCS7DistinguishedName {
    public final String cn;
    public final String subject;
    public final String issuer;
    public final String serial;

    public PKCS7DistinguishedName(String cn, String subject, String issuer, String serial) {
        this.cn = cn != null ? cn : "";
        this.subject = subject != null ? subject : "";
        this.issuer = issuer != null ? issuer : "";
        this.serial = serial != null ? serial : "";
    }

    @Override
    public String toString() {
        return subject.isEmpty() ? cn : subject;
    }
}
