package org.rupdf;

import java.util.Map;

/**
 * Interactive PDF AcroForm field widget (text, checkbox, radio button, combo box, list box,
 * push button, or digital signature).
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

    PDFWidget(long handle) {
        super(handle);
    }

    public String getFieldName() {
        return JsonMini.asString(info().get("field_name"));
    }

    public String getFieldTypeName() {
        return JsonMini.asString(info().get("field_type"));
    }

    public int getFieldType() {
        String name = getFieldTypeName();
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

    public String getValue() {
        return JsonMini.asStringOrEmpty(info().get("field_value"));
    }

    public boolean setValue(String value) {
        NativeBridge.pdfWidgetSetValue(requireHandle(), value != null ? value : "");
        return true;
    }

    public boolean toggle() {
        return NativeBridge.pdfWidgetToggle(requireHandle());
    }

    public boolean isSigned() {
        Map<String, Object> m = info();
        return JsonMini.asBoolean(m.get("is_signed"), false);
    }
}
