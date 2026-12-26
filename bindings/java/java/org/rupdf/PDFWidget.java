package org.rupdf;

import java.util.ArrayList;
import java.util.List;
import java.util.Map;

/**
 * Interactive PDF {@code /AcroForm} field widget (text, checkbox, radio button, combo box, list
 * box, push button, or digital signature).
 */
public class PDFWidget extends PDFAnnotation {
    public static final int TYPE_UNKNOWN = 0;
    public static final int TYPE_BUTTON = 1;
    public static final int TYPE_CHECKBOX = 2;
    public static final int TYPE_COMBOBOX = 3;
    public static final int TYPE_LISTBOX = 4;
    public static final int TYPE_RADIOBUTTON = 5;
    public static final int TYPE_SIGNATURE = 6;
    public static final int TYPE_TEXT = 7;

    public static final int TX_FORMAT_NONE = 0;
    public static final int TX_FORMAT_NUMBER = 1;
    public static final int TX_FORMAT_SPECIAL = 2;
    public static final int TX_FORMAT_DATE = 3;
    public static final int TX_FORMAT_TIME = 4;

    /** Positioned character inside a {@link TextWidgetLineLayout}. */
    public static final class TextWidgetCharLayout {
        public final int index;
        public final String ch;
        public final Rect rect;

        public TextWidgetCharLayout(int index, String ch, Rect rect) {
            this.index = index;
            this.ch = ch;
            this.rect = rect;
        }
    }

    /** Positioned text line inside a {@link TextWidgetLayout}. */
    public static final class TextWidgetLineLayout {
        public final int index;
        public final String text;
        public final Rect rect;
        public final TextWidgetCharLayout[] chars;

        public TextWidgetLineLayout(int index, String text, Rect rect, TextWidgetCharLayout[] chars) {
            this.index = index;
            this.text = text;
            this.rect = rect;
            this.chars = chars;
        }
    }

    /** Complete layout geometry of a text widget returned by {@link #layoutTextWidget()}. */
    public static final class TextWidgetLayout {
        public final Matrix matrix;
        public final Matrix invMatrix;
        public final TextWidgetLineLayout[] lines;

        public TextWidgetLayout(Matrix matrix, Matrix invMatrix, TextWidgetLineLayout[] lines) {
            this.matrix = matrix;
            this.invMatrix = invMatrix;
            this.lines = lines;
        }
    }

    /** Signature verification details returned by {@link #verify(PKCS7Verifier)}. */
    public static final class SignatureVerifyResult {
        public final boolean signed;
        public final boolean digestMatches;
        public final boolean signatureValid;
        public final boolean certificateTrusted;
        public final boolean hasLaterChanges;
        public final boolean allowedByLocks;
        public final String signerName;
        public final String reason;
        public final String location;
        public final List<String> warnings;

        public SignatureVerifyResult(
                boolean signed,
                boolean digestMatches,
                boolean signatureValid,
                boolean certificateTrusted,
                boolean hasLaterChanges,
                boolean allowedByLocks,
                String signerName,
                String reason,
                String location,
                List<String> warnings) {
            this.signed = signed;
            this.digestMatches = digestMatches;
            this.signatureValid = signatureValid;
            this.certificateTrusted = certificateTrusted;
            this.hasLaterChanges = hasLaterChanges;
            this.allowedByLocks = allowedByLocks;
            this.signerName = signerName;
            this.reason = reason;
            this.location = location;
            this.warnings = warnings;
        }

        public boolean isValid() {
            return signed && digestMatches && signatureValid && (!hasLaterChanges || allowedByLocks);
        }
    }

    private boolean editing;

    PDFWidget(long handle) {
        super(handle);
    }

    public int getFieldType() {
        Map<String, Object> m = info();
        int code = JsonMini.asInt(m.get("field_type"), TYPE_UNKNOWN);
        if (code != TYPE_UNKNOWN) {
            return code;
        }
        String name = JsonMini.asString(m.get("field_type_name"));
        if (name == null) return TYPE_UNKNOWN;
        return switch (name) {
            case "button" -> TYPE_BUTTON;
            case "checkbox" -> TYPE_CHECKBOX;
            case "combobox" -> TYPE_COMBOBOX;
            case "listbox" -> TYPE_LISTBOX;
            case "radiobutton" -> TYPE_RADIOBUTTON;
            case "signature" -> TYPE_SIGNATURE;
            case "text" -> TYPE_TEXT;
            default -> TYPE_UNKNOWN;
        };
    }

    public String getFieldTypeName() {
        return JsonMini.asString(info().get("field_type_name"));
    }

    public int getFieldFlags() {
        return JsonMini.asInt(info().get("field_flags"), 0);
    }

    @Override
    public String getName() {
        return getFieldName();
    }

    public String getFieldName() {
        return JsonMini.asString(info().get("field_name"));
    }

    public String getLabel() {
        return JsonMini.asString(info().get("field_label"));
    }

    public String getValue() {
        return JsonMini.asStringOrEmpty(info().get("field_value"));
    }

    public boolean setValue(String value) {
        return setTextValue(value);
    }

    public boolean setTextValue(String value) {
        return NativeBridge.pdfWidgetSetTextValue(requireHandle(), value != null ? value : "");
    }

    public boolean setChoiceValue(String value) {
        return NativeBridge.pdfWidgetSetChoiceValue(requireHandle(), value != null ? value : "", -1);
    }

    public boolean setChoiceValue(int optionIndex) {
        return NativeBridge.pdfWidgetSetChoiceValue(requireHandle(), null, optionIndex);
    }

    public boolean toggle() {
        return NativeBridge.pdfWidgetToggle(requireHandle());
    }

    public boolean isReadOnly() {
        return JsonMini.asBoolean(info().get("is_read_only"), false);
    }

    public boolean isComb() {
        return JsonMini.asBoolean(info().get("is_comb"), false);
    }

    public boolean isMultiline() {
        return JsonMini.asBoolean(info().get("is_multiline"), false);
    }

    public boolean isPassword() {
        return JsonMini.asBoolean(info().get("is_password"), false);
    }

    public int getMaxLen() {
        return JsonMini.asInt(info().get("max_len"), 0);
    }

    public String[] getOptions() {
        List<Object> raw = JsonMini.asArray(info().get("options"));
        String[] out = new String[raw.size()];
        for (int i = 0; i < raw.size(); i++) {
            out[i] = JsonMini.asStringOrEmpty(raw.get(i));
        }
        return out;
    }

    public String[] getExportValues() {
        List<Object> raw = JsonMini.asArray(info().get("export_values"));
        String[] out = new String[raw.size()];
        for (int i = 0; i < raw.size(); i++) {
            out[i] = JsonMini.asStringOrEmpty(raw.get(i));
        }
        return out;
    }

    // --- Signatures ---

    public boolean isSigned() {
        return JsonMini.asBoolean(info().get("is_signed"), false);
    }

    public boolean sign(PKCS7Signer signer) {
        return sign(signer, null, null);
    }

    public boolean sign(PKCS7Signer signer, String reason, String location) {
        return NativeBridge.pdfWidgetSign(requireHandle(), signer.requireHandle(), reason, location);
    }

    public void clearSignature() {
        NativeBridge.pdfWidgetClearSignature(requireHandle());
    }

    public boolean checkCertificate(PKCS7Verifier verifier) {
        return verify(verifier).certificateTrusted;
    }

    public boolean checkDigest() {
        return verify(null).digestMatches;
    }

    public boolean incrementalChangeSinceSigning() {
        return verify(null).hasLaterChanges;
    }

    public SignatureVerifyResult verify() {
        return verify(null);
    }

    public SignatureVerifyResult verify(PKCS7Verifier verifier) {
        long vh = verifier != null ? verifier.rawHandleOrZero() : 0L;
        Map<String, Object> m = JsonMini.asObject(JsonMini.parse(
                NativeBridge.pdfWidgetVerifyJson(requireHandle(), vh)));
        List<Object> warnRaw = JsonMini.asArray(m.get("warnings"));
        List<String> warnings = new ArrayList<>(warnRaw.size());
        for (Object w : warnRaw) {
            warnings.add(JsonMini.asStringOrEmpty(w));
        }
        return new SignatureVerifyResult(
                JsonMini.asBoolean(m.get("signed"), false),
                JsonMini.asBoolean(m.get("digest_matches"), false),
                JsonMini.asBoolean(m.get("signature_valid"), false),
                JsonMini.asBoolean(m.get("certificate_trusted"), false),
                JsonMini.asBoolean(m.get("has_later_changes"), false),
                JsonMini.asBoolean(m.get("allowed_by_locks"), true),
                JsonMini.asString(m.get("signer_name")),
                JsonMini.asString(m.get("reason")),
                JsonMini.asString(m.get("location")),
                warnings);
    }

    // --- Text widget layout & UI editing state ---

    public TextWidgetLayout layoutTextWidget() {
        Map<String, Object> m = JsonMini.asObject(JsonMini.parse(
                NativeBridge.pdfWidgetLayoutJson(requireHandle())));
        float[] mat = JsonMini.asFloatArray(m.get("matrix"));
        float[] inv = JsonMini.asFloatArray(m.get("inv_matrix"));
        Matrix matrix = mat.length >= 6
                ? new Matrix(mat[0], mat[1], mat[2], mat[3], mat[4], mat[5])
                : Matrix.Identity();
        Matrix invMatrix = inv.length >= 6
                ? new Matrix(inv[0], inv[1], inv[2], inv[3], inv[4], inv[5])
                : Matrix.Identity();
        List<Object> rawLines = JsonMini.asArray(m.get("lines"));
        TextWidgetLineLayout[] lines = new TextWidgetLineLayout[rawLines.size()];
        for (int i = 0; i < rawLines.size(); i++) {
            Map<String, Object> lm = JsonMini.asObject(rawLines.get(i));
            List<Object> rawChars = JsonMini.asArray(lm.get("chars"));
            TextWidgetCharLayout[] chars = new TextWidgetCharLayout[rawChars.size()];
            for (int c = 0; c < rawChars.size(); c++) {
                Map<String, Object> cm = JsonMini.asObject(rawChars.get(c));
                chars[c] = new TextWidgetCharLayout(
                        JsonMini.asInt(cm.get("index"), c),
                        JsonMini.asStringOrEmpty(cm.get("ch")),
                        JsonMini.asRect(cm.get("rect")));
            }
            lines[i] = new TextWidgetLineLayout(
                    JsonMini.asInt(lm.get("index"), i),
                    JsonMini.asStringOrEmpty(lm.get("text")),
                    JsonMini.asRect(lm.get("rect")),
                    chars);
        }
        return new TextWidgetLayout(matrix, invMatrix, lines);
    }

    public boolean editingState() {
        return editing;
    }

    public boolean isEditing() {
        return editing;
    }

    public void setEditingState(boolean editing) {
        this.editing = editing;
    }

    @Override
    public boolean update() {
        return super.update();
    }
}
