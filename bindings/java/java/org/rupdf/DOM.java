package org.rupdf;

import java.nio.charset.StandardCharsets;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.Objects;

/**
 * Editable XML and HTML DOM tree and node cursor backed by RuPDF's native XML and HTML parsers.
 *
 * <p>A root {@code DOM} created via {@link #parse(String)}, {@link #parse(byte[])},
 * {@link #parse(Buffer)}, {@link #parseXML(String)}, or {@link Story#document()} owns the native
 * DOM tree handle. Node cursors returned by {@link #root()}, {@link #body()}, {@link #find},
 * {@link #firstChild()}, {@link #nextSibling()}, and sibling/parent accessors share the owning
 * tree without allocating extra native handle slots.
 */
public class DOM extends NativeHandle {
    private final DOM owner;
    private final int nodeId;

    DOM(long handle) {
        super(handle, true);
        this.owner = this;
        int rootElem = NativeBridge.domNavigate(handle, 0, 0);
        this.nodeId = rootElem >= 0 ? rootElem : 0;
    }

    private DOM(DOM owner, int nodeId) {
        super(owner.requireHandle(), false);
        this.owner = owner;
        this.nodeId = nodeId;
    }

    /** Parses XML or HTML markup from a UTF-8 {@link String}. */
    public static DOM parse(String markup) {
        Objects.requireNonNull(markup, "markup must not be null");
        return parse(markup.getBytes(StandardCharsets.UTF_8));
    }

    /** Parses XML or HTML markup from UTF-8 bytes. */
    public static DOM parse(byte[] utf8Bytes) {
        Objects.requireNonNull(utf8Bytes, "utf8Bytes must not be null");
        return new DOM(NativeBridge.domParse(utf8Bytes, false));
    }

    /** Parses XML or HTML markup from a native {@link Buffer}. */
    public static DOM parse(Buffer buffer) {
        Objects.requireNonNull(buffer, "buffer must not be null");
        return parse(buffer.getBytes());
    }

    /** Parses strict well-formed XML markup from a {@link String}. */
    public static DOM parseXML(String xml) {
        Objects.requireNonNull(xml, "xml must not be null");
        return parseXML(xml.getBytes(StandardCharsets.UTF_8));
    }

    /** Parses strict well-formed XML markup from UTF-8 bytes. */
    public static DOM parseXML(byte[] utf8Bytes) {
        Objects.requireNonNull(utf8Bytes, "utf8Bytes must not be null");
        return new DOM(NativeBridge.domParse(utf8Bytes, true));
    }

    /** Parses HTML5 markup from a {@link String}. */
    public static DOM parseHTML(String html) {
        return parse(html);
    }

    private long treeHandle() {
        return owner.requireHandle();
    }

    private DOM wrap(int targetId) {
        return targetId < 0 ? null : new DOM(owner, targetId);
    }

    /** Returns the root element of this DOM tree. */
    public DOM root() {
        return wrap(NativeBridge.domNavigate(treeHandle(), 0, 0));
    }

    /** Returns the HTML {@code <body>} element (or root element for XML documents). */
    public DOM body() {
        return wrap(NativeBridge.domNavigate(treeHandle(), 0, 1));
    }

    /** Finds the first descendant matching {@code tag}, {@code attribute}, and {@code value} (any may be null). */
    public DOM find(String tag, String attribute, String value) {
        return wrap(NativeBridge.domFind(treeHandle(), nodeId, false, tag, attribute, value));
    }

    /** Finds the first descendant element with tag {@code tag}. */
    public DOM find(String tag) {
        return find(tag, null, null);
    }

    /** Finds the next node in document order after this node matching {@code tag}, {@code attribute}, and {@code value}. */
    public DOM findNext(String tag, String attribute, String value) {
        return wrap(NativeBridge.domFind(treeHandle(), nodeId, true, tag, attribute, value));
    }

    /** Finds the next element in document order after this node with tag {@code tag}. */
    public DOM findNext(String tag) {
        return findNext(tag, null, null);
    }

    /** Returns {@code true} if this cursor points to an element node. */
    public boolean isElement() {
        return NativeBridge.domNodeKind(treeHandle(), nodeId) == 1;
    }

    /** Returns {@code true} if this cursor points to a text node. */
    public boolean isText() {
        return NativeBridge.domNodeKind(treeHandle(), nodeId) == 2;
    }

    /** Returns the tag name of this element, or {@code null} for text/document nodes. */
    public String getTag() {
        return NativeBridge.domGetTag(treeHandle(), nodeId);
    }

    /** Returns the concatenated text content of this node and its descendants. */
    public String getText() {
        return NativeBridge.domGetText(treeHandle(), nodeId);
    }

    /** Replaces the text content of this node. */
    public DOM setText(String text) {
        NativeBridge.domSetText(treeHandle(), nodeId, text);
        return this;
    }

    /** Returns the value of attribute {@code name}, or {@code null} if not present. */
    public String getAttribute(String name) {
        return NativeBridge.domGetAttribute(treeHandle(), nodeId, name);
    }

    /** Returns an immutable map of all attributes recorded on this element. */
    public Map<String, String> getAttributes() {
        String json = NativeBridge.domGetAttributesJson(treeHandle(), nodeId);
        Map<String, Object> raw = JsonMini.asObject(JsonMini.parse(json));
        Map<String, String> out = new LinkedHashMap<>(raw.size());
        for (Map.Entry<String, Object> e : raw.entrySet()) {
            out.put(e.getKey(), JsonMini.asStringOrEmpty(e.getValue()));
        }
        return Collections.unmodifiableMap(out);
    }

    /** Sets or replaces attribute {@code name} to {@code value} on this element. */
    public DOM setAttribute(String name, String value) {
        NativeBridge.domSetAttribute(treeHandle(), nodeId, name, value != null ? value : "", false);
        return this;
    }

    /** Sets an inline CSS {@code style} property on this element. */
    public DOM setStyle(String property, String value) {
        NativeBridge.domSetAttribute(treeHandle(), nodeId, property, value != null ? value : "", true);
        return this;
    }

    /** Removes attribute {@code name} from this element and returns its previous value, or {@code null}. */
    public String removeAttribute(String name) {
        return NativeBridge.domRemoveAttribute(treeHandle(), nodeId, name);
    }

    /** Returns the first child node, or {@code null} if this node has no children. */
    public DOM firstChild() {
        return wrap(NativeBridge.domNavigate(treeHandle(), nodeId, 2));
    }

    /** Returns the last child node, or {@code null} if this node has no children. */
    public DOM lastChild() {
        return wrap(NativeBridge.domNavigate(treeHandle(), nodeId, 3));
    }

    /** Returns the next sibling node, or {@code null} if none. */
    public DOM nextSibling() {
        return wrap(NativeBridge.domNavigate(treeHandle(), nodeId, 4));
    }

    /** Returns the previous sibling node, or {@code null} if none. */
    public DOM previousSibling() {
        return wrap(NativeBridge.domNavigate(treeHandle(), nodeId, 5));
    }

    /** Returns the parent element, or {@code null} at the root element. */
    public DOM parent() {
        return wrap(NativeBridge.domNavigate(treeHandle(), nodeId, 6));
    }

    /** Creates a detached element node with {@code tag} in this DOM tree. */
    public DOM createElement(String tag) {
        return wrap(NativeBridge.domCreateNode(treeHandle(), tag, false));
    }

    /** Creates a detached text node with {@code content} in this DOM tree. */
    public DOM createTextNode(String content) {
        return wrap(NativeBridge.domCreateNode(treeHandle(), content != null ? content : "", true));
    }

    /** Creates a new child element with {@code tag}, appends it to this element, and returns it. */
    public DOM addChild(String tag) {
        DOM child = createElement(tag);
        return appendChild(child);
    }

    /** Alias for {@link #appendChild(DOM)}. */
    public DOM addChild(DOM child) {
        return appendChild(child);
    }

    /** Appends {@code child} (from the same DOM tree) as the last child of this element. */
    public DOM appendChild(DOM child) {
        requireSameTree(child);
        return wrap(NativeBridge.domMutate(treeHandle(), nodeId, child.nodeId, 0));
    }

    /** Inserts {@code newNode} immediately before this node under the same parent. */
    public DOM insertBefore(DOM newNode) {
        requireSameTree(newNode);
        return wrap(NativeBridge.domMutate(treeHandle(), nodeId, newNode.nodeId, 1));
    }

    /** Inserts {@code newNode} immediately after this node under the same parent. */
    public DOM insertAfter(DOM newNode) {
        requireSameTree(newNode);
        return wrap(NativeBridge.domMutate(treeHandle(), nodeId, newNode.nodeId, 2));
    }

    /** Detaches this node from its parent. */
    public void remove() {
        NativeBridge.domMutate(treeHandle(), nodeId, 0, 3);
    }

    /** Deep-clones this node and its subtree into a new detached node in the same DOM tree. */
    public DOM cloneNode() {
        return wrap(NativeBridge.domMutate(treeHandle(), nodeId, 0, 4));
    }

    /** Serializes this node (or the whole document when called on root) into a native {@link Buffer}. */
    public Buffer saveToBuffer() {
        Buffer buf = new Buffer();
        buf.writeBytes(toXML().getBytes(StandardCharsets.UTF_8));
        return buf;
    }

    /** Serializes this subtree to well-formed XML/HTML markup. */
    public String toXML() {
        return NativeBridge.domSerialize(treeHandle(), nodeId);
    }

    @Override
    public String toString() {
        return toXML();
    }

    private void requireSameTree(DOM other) {
        Objects.requireNonNull(other, "node must not be null");
        if (other.owner != this.owner) {
            throw new RuPdfException("DOM nodes belong to different DOM trees");
        }
    }
}
