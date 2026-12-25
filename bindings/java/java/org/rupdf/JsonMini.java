package org.rupdf;

import java.util.ArrayList;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

/**
 * Minimal zero-dependency RFC 8259 JSON parser used internally to decode structured DTO payloads
 * returned by the Rust JNI layer without requiring Jackson or Gson at runtime.
 */
final class JsonMini {
    private final String input;
    private int pos;

    private JsonMini(String input) {
        this.input = input;
    }

    static Object parse(String json) {
        if (json == null || json.isBlank()) {
            return null;
        }
        JsonMini parser = new JsonMini(json);
        Object value = parser.readValue();
        parser.skipWhitespace();
        if (parser.pos != parser.input.length()) {
            throw new RuPdfException("Trailing characters in JSON at offset " + parser.pos);
        }
        return value;
    }

    @SuppressWarnings("unchecked")
    static Map<String, Object> asObject(Object value) {
        if (value instanceof Map<?, ?> map) {
            return (Map<String, Object>) map;
        }
        return Collections.emptyMap();
    }

    @SuppressWarnings("unchecked")
    static List<Object> asArray(Object value) {
        if (value instanceof List<?> list) {
            return (List<Object>) list;
        }
        return Collections.emptyList();
    }

    static String asString(Object value) {
        return value instanceof String s ? s : null;
    }

    static String asStringOrEmpty(Object value) {
        return value instanceof String s ? s : "";
    }

    static boolean asBoolean(Object value, boolean fallback) {
        return value instanceof Boolean b ? b : fallback;
    }

    static int asInt(Object value, int fallback) {
        return value instanceof Number n ? n.intValue() : fallback;
    }

    static float asFloat(Object value, float fallback) {
        return value instanceof Number n ? n.floatValue() : fallback;
    }

    static float[] asFloatArray(Object value) {
        List<Object> list = asArray(value);
        float[] out = new float[list.size()];
        for (int i = 0; i < list.size(); i++) {
            out[i] = asFloat(list.get(i), 0.0f);
        }
        return out;
    }

    static Rect asRect(Object value) {
        float[] a = asFloatArray(value);
        if (a.length < 4) {
            return new Rect();
        }
        return new Rect(a[0], a[1], a[2], a[3]);
    }

    static Quad asQuad(Object value) {
        float[] a = asFloatArray(value);
        if (a.length < 8) {
            return new Quad(0, 0, 0, 0, 0, 0, 0, 0);
        }
        return new Quad(a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7]);
    }

    private Object readValue() {
        skipWhitespace();
        if (pos >= input.length()) {
            throw new RuPdfException("Unexpected end of JSON");
        }
        char ch = input.charAt(pos);
        return switch (ch) {
            case '{' -> readObject();
            case '[' -> readArray();
            case '"' -> readString();
            case 't' -> readLiteral("true", Boolean.TRUE);
            case 'f' -> readLiteral("false", Boolean.FALSE);
            case 'n' -> readLiteral("null", null);
            default -> readNumber();
        };
    }

    private Map<String, Object> readObject() {
        pos++; // '{'
        Map<String, Object> map = new LinkedHashMap<>();
        skipWhitespace();
        if (peek('}')) {
            pos++;
            return map;
        }
        while (true) {
            skipWhitespace();
            String key = readString();
            skipWhitespace();
            expect(':');
            Object val = readValue();
            map.put(key, val);
            skipWhitespace();
            if (peek(',')) {
                pos++;
            } else if (peek('}')) {
                pos++;
                return map;
            } else {
                throw new RuPdfException("Expected ',' or '}' in JSON object at " + pos);
            }
        }
    }

    private List<Object> readArray() {
        pos++; // '['
        List<Object> list = new ArrayList<>();
        skipWhitespace();
        if (peek(']')) {
            pos++;
            return list;
        }
        while (true) {
            list.add(readValue());
            skipWhitespace();
            if (peek(',')) {
                pos++;
            } else if (peek(']')) {
                pos++;
                return list;
            } else {
                throw new RuPdfException("Expected ',' or ']' in JSON array at " + pos);
            }
        }
    }

    private String readString() {
        expect('"');
        StringBuilder sb = new StringBuilder();
        while (pos < input.length()) {
            char ch = input.charAt(pos++);
            if (ch == '"') {
                return sb.toString();
            }
            if (ch == '\\') {
                if (pos >= input.length()) {
                    throw new RuPdfException("Unterminated escape in JSON string");
                }
                char esc = input.charAt(pos++);
                switch (esc) {
                    case '"', '\\', '/' -> sb.append(esc);
                    case 'b' -> sb.append('\b');
                    case 'f' -> sb.append('\f');
                    case 'n' -> sb.append('\n');
                    case 'r' -> sb.append('\r');
                    case 't' -> sb.append('\t');
                    case 'u' -> {
                        if (pos + 4 > input.length()) {
                            throw new RuPdfException("Truncated \\u escape in JSON");
                        }
                        int code = Integer.parseInt(input.substring(pos, pos + 4), 16);
                        sb.append((char) code);
                        pos += 4;
                    }
                    default -> throw new RuPdfException("Invalid JSON escape \\" + esc);
                }
            } else {
                sb.append(ch);
            }
        }
        throw new RuPdfException("Unterminated JSON string");
    }

    private Object readLiteral(String literal, Object value) {
        if (!input.startsWith(literal, pos)) {
            throw new RuPdfException("Expected " + literal + " at offset " + pos);
        }
        pos += literal.length();
        return value;
    }

    private Number readNumber() {
        int start = pos;
        if (peek('-')) {
            pos++;
        }
        boolean isFloat = false;
        while (pos < input.length()) {
            char ch = input.charAt(pos);
            if (ch >= '0' && ch <= '9') {
                pos++;
            } else if (ch == '.' || ch == 'e' || ch == 'E' || ch == '+' || ch == '-') {
                isFloat = true;
                pos++;
            } else {
                break;
            }
        }
        String raw = input.substring(start, pos);
        if (raw.isEmpty()) {
            throw new RuPdfException("Invalid JSON number at offset " + start);
        }
        if (isFloat) {
            return Double.parseDouble(raw);
        }
        try {
            return Long.parseLong(raw);
        } catch (NumberFormatException ignored) {
            return Double.parseDouble(raw);
        }
    }

    private void skipWhitespace() {
        while (pos < input.length()) {
            char ch = input.charAt(pos);
            if (ch == ' ' || ch == '\t' || ch == '\r' || ch == '\n') {
                pos++;
            } else {
                break;
            }
        }
    }

    private boolean peek(char expected) {
        return pos < input.length() && input.charAt(pos) == expected;
    }

    private void expect(char expected) {
        if (pos >= input.length() || input.charAt(pos) != expected) {
            throw new RuPdfException("Expected '" + expected + "' at JSON offset " + pos);
        }
        pos++;
    }
}
