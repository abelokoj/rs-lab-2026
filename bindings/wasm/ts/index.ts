/**
 * Ergonomic TypeScript bindings for `@rupdf/wasm`.
 *
 * Exposes all 27 WebAssembly parity classes from `parity/api.tsv` plus `StructuredTextWalker`,
 * `Outline`, `Link`, `Matrix`, `Rect`, `Quad`, `ProgressiveDocument`, `Barcode`, `OcrEngine`,
 * and `RenderPool`. Every WASM-backed class supports both explicit `destroy()` and TypeScript
 * 5.2+ `using` blocks via `[Symbol.dispose]()`.
 */

import {
  AnnotationInfo,
  CompareReport,
  DecodedBarcode,
  DisposableHandle,
  Link,
  LinkTarget,
  Matrix,
  MatrixLike,
  OcrResult,
  Outline,
  PathSegment,
  Point,
  Quad,
  RawBBoxDevice,
  RawBuffer,
  RawColorSpace,
  RawDevice,
  RawDisplayList,
  RawDisplayListDevice,
  RawDocument,
  RawDocumentWriter,
  RawDrawDevice,
  RawFont,
  RawImage,
  RawOcrEngine,
  RawOutlineIterator,
  RawPDFAnnotation,
  RawPDFDocument,
  RawPDFGraftMap,
  RawPDFObject,
  RawPDFPage,
  RawPDFWidget,
  RawPage,
  RawPath,
  RawPixmap,
  RawProgressiveDocument,
  RawShade,
  RawStory,
  RawStrokeState,
  RawStructuredText,
  RawText,
  RawWasmHandle,
  Rect,
  RectLike,
  SearchHit,
  StoryPlacement,
  StructuredTextBlock,
  StructuredTextChar,
  StructuredTextLine,
  StructuredTextWalker,
  TextGlyphInfo,
  TryLaterError,
  ValidationReport,
  WasmBindingsModule,
  rethrowMappedError,
} from "./types.js";

export * from "./types.js";
export { RenderPool } from "./pool.js";
export type { RenderPageRequest, RenderPageResult, RenderPoolOptions } from "./pool.js";

let wasmModule: WasmBindingsModule | null = null;
let wasmMemory: WebAssembly.Memory | null = null;

/**
 * Initializes the compiled `rupdf_wasm` module.
 *
 * Call once before constructing RuPDF classes, or pass an already loaded `wasm-bindgen` module
 * (useful in custom bundlers, Web Workers, or Node.js tests).
 */
export async function initRuPdf(
  moduleOrUrl?: WasmBindingsModule | string | URL,
  wasmBinaryUrl?: string | URL | BufferSource,
): Promise<void> {
  if (moduleOrUrl && typeof moduleOrUrl === "object" && !(moduleOrUrl instanceof URL)) {
    wasmModule = moduleOrUrl;
    if (typeof moduleOrUrl.default === "function") {
      const exports = await moduleOrUrl.default(wasmBinaryUrl);
      wasmMemory = exports?.memory ?? moduleOrUrl.memory ?? null;
    } else {
      wasmMemory = moduleOrUrl.memory ?? null;
    }
    return;
  }
  const importPath = moduleOrUrl ? String(moduleOrUrl) : "../pkg/rupdf_wasm.js";
  const loaded = (await import(/* @vite-ignore */ importPath)) as WasmBindingsModule;
  if (typeof loaded.default === "function") {
    const exports = await loaded.default(wasmBinaryUrl);
    wasmMemory = exports?.memory ?? loaded.memory ?? null;
  } else {
    wasmMemory = loaded.memory ?? null;
  }
  wasmModule = loaded;
}

/** Returns the active WASM bindings module or throws if {@link initRuPdf} was not called. */
export function getWasmModule(): WasmBindingsModule {
  if (wasmModule === null) {
    throw new Error("RuPDF WASM not initialized. Call `await initRuPdf()` first.");
  }
  return wasmModule;
}

/** Returns the active WASM linear memory, if available for zero-copy `Uint8Array` views. */
export function getWasmMemory(): WebAssembly.Memory | null {
  return wasmMemory;
}

/** Returns the `rupdf-wasm` version string. */
export function version(): string {
  return getWasmModule().version();
}

// ---------------------------------------------------------------------------
// ColorParams & ColorSpace
// ---------------------------------------------------------------------------

export class ColorParams extends DisposableHandle<
  RawWasmHandle & { renderingIntent(): number; blackPoint(): boolean; overprint(): number }
> {
  public static readonly PERCEPTUAL = 0;
  public static readonly RELATIVE_COLORIMETRIC = 1;
  public static readonly SATURATION = 2;
  public static readonly ABSOLUTE_COLORIMETRIC = 3;

  public constructor(renderingIntent = 1, blackPoint = true, overprint = 0) {
    const mod = getWasmModule();
    super(new mod.ColorParams(renderingIntent, blackPoint, overprint));
  }

  public get renderingIntent(): number {
    return this.requireRaw().renderingIntent();
  }

  public get blackPoint(): boolean {
    return this.requireRaw().blackPoint();
  }

  public get overprint(): number {
    return this.requireRaw().overprint();
  }

  /** @internal */
  public _raw(): RawWasmHandle {
    return this.requireRaw();
  }
}

export class ColorSpace extends DisposableHandle<RawColorSpace> {
  private constructor(raw: RawColorSpace) {
    super(raw);
  }

  public static get DeviceGray(): ColorSpace {
    return new ColorSpace(getWasmModule().ColorSpace.deviceGray());
  }

  public static get DeviceRGB(): ColorSpace {
    return new ColorSpace(getWasmModule().ColorSpace.deviceRGB());
  }

  public static get DeviceBGR(): ColorSpace {
    return new ColorSpace(getWasmModule().ColorSpace.deviceBGR());
  }

  public static get DeviceCMYK(): ColorSpace {
    return new ColorSpace(getWasmModule().ColorSpace.deviceCMYK());
  }

  public static fromIcc(profile: Uint8Array, components: number): ColorSpace {
    return new ColorSpace(getWasmModule().ColorSpace.fromIcc(profile, components));
  }

  public getNumberOfComponents(): number {
    return this.requireRaw().getNumberOfComponents();
  }

  public getName(): string {
    return this.requireRaw().getName();
  }

  /** @internal */
  public _raw(): RawColorSpace {
    return this.requireRaw();
  }
}

// ---------------------------------------------------------------------------
// Pixmap, Font, Image, Shade, Path, StrokeState, Text
// ---------------------------------------------------------------------------

export class Pixmap extends DisposableHandle<RawPixmap> {
  public constructor(
    colorSpace: ColorSpace,
    x: number,
    y: number,
    width: number,
    height: number,
    alpha = false,
  ) {
    const mod = getWasmModule();
    super(new mod.Pixmap(colorSpace._raw(), x, y, width, height, alpha));
  }

  /** @internal */
  public static _fromRaw(raw: RawPixmap): Pixmap {
    const instance = Object.create(Pixmap.prototype) as Pixmap;
    (instance as unknown as { raw: RawPixmap | null }).raw = raw;
    return instance;
  }

  public clear(value = 255): void {
    this.requireRaw().clear(value);
  }

  public getX(): number { return this.requireRaw().getX(); }
  public getY(): number { return this.requireRaw().getY(); }
  public getWidth(): number { return this.requireRaw().getWidth(); }
  public getHeight(): number { return this.requireRaw().getHeight(); }
  public getNumberOfComponents(): number { return this.requireRaw().getNumberOfComponents(); }
  public getAlpha(): boolean { return this.requireRaw().getAlpha(); }
  public getStride(): number { return this.requireRaw().getStride(); }

  public getBounds(): [number, number, number, number] {
    const b = this.requireRaw().getBounds();
    return [b[0] ?? 0, b[1] ?? 0, b[2] ?? 0, b[3] ?? 0];
  }

  /** Returns owned 8-bit native-colorspace sample bytes as a `Uint8Array`. */
  public getPixels(): Uint8Array {
    return this.requireRaw().getPixels();
  }

  /** Returns tightly packed RGBA8888 bytes (`width * height * 4`) suitable for `<canvas>`. */
  public asRgbaBytes(): Uint8Array {
    return this.requireRaw().asRgbaBytes();
  }

  /**
   * Returns a zero-copy `Uint8Array` view directly over WASM linear memory when linear memory
   * is available, falling back to an owned copy otherwise. Note: views become invalid after
   * subsequent WASM heap growth or `destroy()`.
   */
  public asRgbaView(): Uint8Array {
    const mem = getWasmMemory();
    if (mem !== null) {
      const raw = this.requireRaw();
      const ptr = raw.prepareRgbaView();
      const len = raw.rgbaViewLength();
      return new Uint8Array(mem.buffer, ptr, len);
    }
    return this.asRgbaBytes();
  }

  /** Converts RGBA bytes directly into a browser/worker `ImageData` for `ctx.putImageData()`. */
  public toImageData(): ImageData {
    const rgba = this.asRgbaBytes();
    const clamped: Uint8ClampedArray<ArrayBuffer> = new Uint8ClampedArray(rgba.length);
    clamped.set(rgba);
    return new ImageData(clamped, this.getWidth(), this.getHeight());
  }

  public gamma(gamma: number): void { this.requireRaw().gamma(gamma); }
  public invert(): void { this.requireRaw().invert(); }
  public invertLuminance(): void { this.requireRaw().invertLuminance(); }
  public tint(blackRgb: number, whiteRgb: number): void { this.requireRaw().tint(blackRgb, whiteRgb); }
  public setResolution(xres: number, yres: number): void { this.requireRaw().setResolution(xres, yres); }
  public asPNG(): Uint8Array { return this.requireRaw().asPNG(); }
  public asJPEG(quality = 85): Uint8Array { return this.requireRaw().asJPEG(quality); }

  /** @internal */
  public _raw(): RawPixmap {
    return this.requireRaw();
  }
}

export class Font extends DisposableHandle<RawFont> {
  public constructor(bytesOrName: Uint8Array | string, index = 0) {
    const mod = getWasmModule();
    super(typeof bytesOrName === "string" ? mod.Font.fromName(bytesOrName) : new mod.Font(bytesOrName, index));
  }

  public getName(): string { return this.requireRaw().getName(); }
  public isBold(): boolean { return this.requireRaw().isBold(); }
  public isItalic(): boolean { return this.requireRaw().isItalic(); }
  public isSerif(): boolean { return this.requireRaw().isSerif(); }
  public isMonospace(): boolean { return this.requireRaw().isMonospace(); }
  public getGlyphCount(): number { return this.requireRaw().getGlyphCount(); }
  public getBBox(): Rect { return Rect.from(this.requireRaw().getBBox()); }
  public encodeCharacter(unicode: number): number { return this.requireRaw().encodeCharacter(unicode); }
  public advanceGlyph(glyphId: number, vertical = false): number {
    return this.requireRaw().advanceGlyph(glyphId, vertical);
  }

  /** @internal */
  public _raw(): RawFont { return this.requireRaw(); }
}

export class Image extends DisposableHandle<RawImage> {
  public constructor(source: Uint8Array | Pixmap) {
    const mod = getWasmModule();
    super(source instanceof Pixmap ? mod.Image.fromPixmap(source._raw()) : new mod.Image(source));
  }

  public getWidth(): number { return this.requireRaw().getWidth(); }
  public getHeight(): number { return this.requireRaw().getHeight(); }
  public getBitsPerComponent(): number { return this.requireRaw().getBitsPerComponent(); }
  public toPixmap(): Pixmap { return Pixmap._fromRaw(this.requireRaw().toPixmap()); }

  /** @internal */
  public _raw(): RawImage { return this.requireRaw(); }
}

export class Shade extends DisposableHandle<RawShade> {
  private constructor(raw: RawShade) {
    super(raw);
  }

  public static createAxial(
    colorSpace: ColorSpace,
    x0: number,
    y0: number,
    x1: number,
    y1: number,
    startColor: readonly number[],
    endColor: readonly number[],
    extendStart = true,
    extendEnd = true,
  ): Shade {
    return new Shade(
      getWasmModule().Shade.createAxial(
        colorSpace._raw(),
        x0,
        y0,
        x1,
        y1,
        new Float32Array(startColor),
        new Float32Array(endColor),
        extendStart,
        extendEnd,
      ),
    );
  }

  public getBounds(): Rect {
    return Rect.from(this.requireRaw().getBounds());
  }

  /** @internal */
  public _raw(): RawShade { return this.requireRaw(); }
}

export class StrokeState extends DisposableHandle<RawStrokeState> {
  public static readonly LINE_CAP_BUTT = 0;
  public static readonly LINE_CAP_ROUND = 1;
  public static readonly LINE_CAP_SQUARE = 2;
  public static readonly LINE_CAP_TRIANGLE = 3;

  public static readonly LINE_JOIN_MITER = 0;
  public static readonly LINE_JOIN_ROUND = 1;
  public static readonly LINE_JOIN_BEVEL = 2;
  public static readonly LINE_JOIN_MITER_XPS = 3;

  public constructor(
    lineWidth = 1,
    startCap = 0,
    dashCap = 0,
    endCap = 0,
    lineJoin = 0,
    miterLimit = 10,
    dashPhase = 0,
    dashes: readonly number[] = [],
  ) {
    const mod = getWasmModule();
    super(
      new mod.StrokeState(
        startCap,
        dashCap,
        endCap,
        lineJoin,
        lineWidth,
        miterLimit,
        dashPhase,
        new Float32Array(dashes),
      ),
    );
  }

  public getLineWidth(): number {
    return this.requireRaw().getLineWidth();
  }

  /** @internal */
  public _raw(): RawStrokeState { return this.requireRaw(); }
}

export class Path extends DisposableHandle<RawPath> {
  public constructor() {
    super(new (getWasmModule().Path)());
  }

  public moveTo(x: number, y: number): this { this.requireRaw().moveTo(x, y); return this; }
  public lineTo(x: number, y: number): this { this.requireRaw().lineTo(x, y); return this; }
  public curveTo(cx1: number, cy1: number, cx2: number, cy2: number, ex: number, ey: number): this {
    this.requireRaw().curveTo(cx1, cy1, cx2, cy2, ex, ey);
    return this;
  }
  public quadTo(cx: number, cy: number, ex: number, ey: number): this {
    this.requireRaw().quadTo(cx, cy, ex, ey);
    return this;
  }
  public rect(x0: number, y0: number, x1: number, y1: number): this {
    this.requireRaw().rect(x0, y0, x1, y1);
    return this;
  }
  public closePath(): this { this.requireRaw().closePath(); return this; }
  public transform(matrix: MatrixLike): this {
    this.requireRaw().transform(Matrix.from(matrix).toFloat32Array());
    return this;
  }

  public getBounds(stroke?: StrokeState): Rect {
    return Rect.from(stroke ? this.requireRaw().getStrokedBounds(stroke._raw()) : this.requireRaw().getBounds());
  }

  public getSegments(): PathSegment[] {
    return JSON.parse(this.requireRaw().segmentsJson()) as PathSegment[];
  }

  /** @internal */
  public _raw(): RawPath { return this.requireRaw(); }
}

export class Text extends DisposableHandle<RawText> {
  public constructor() {
    super(new (getWasmModule().Text)());
  }

  public showString(font: Font, matrix: MatrixLike, content: string, vertical = false): this {
    this.requireRaw().showString(font._raw(), Matrix.from(matrix).toFloat32Array(), content, vertical);
    return this;
  }

  public getBounds(): Rect {
    return Rect.from(this.requireRaw().getBounds());
  }

  public getGlyphs(): TextGlyphInfo[] {
    const raw = JSON.parse(this.requireRaw().walkJson()) as Array<{
      font_name: string;
      matrix: [number, number, number, number, number, number];
      glyph: number;
      unicode: number;
      wmode: number;
    }>;
    return raw.map((g) => ({
      fontName: g.font_name,
      matrix: Matrix.from(g.matrix),
      glyph: g.glyph,
      unicode: g.unicode,
      wmode: g.wmode,
    }));
  }

  /** @internal */
  public _raw(): RawText { return this.requireRaw(); }
}

// ---------------------------------------------------------------------------
// Device, DrawDevice, DisplayListDevice, BBoxDevice
// ---------------------------------------------------------------------------

export class Device extends DisposableHandle<RawDevice> {
  protected constructor(raw: RawDevice) {
    super(raw);
  }

  /** @internal */
  public static _fromRaw(raw: RawDevice): Device {
    return new Device(raw);
  }

  public fillPath(
    path: Path,
    evenOdd: boolean,
    ctm: MatrixLike,
    colorSpace: ColorSpace,
    color: readonly number[],
    alpha = 1,
  ): void {
    this.requireRaw().fillPath(
      path._raw(),
      evenOdd,
      Matrix.from(ctm).toFloat32Array(),
      colorSpace._raw(),
      new Float32Array(color),
      alpha,
    );
  }

  public strokePath(
    path: Path,
    stroke: StrokeState,
    ctm: MatrixLike,
    colorSpace: ColorSpace,
    color: readonly number[],
    alpha = 1,
  ): void {
    this.requireRaw().strokePath(
      path._raw(),
      stroke._raw(),
      Matrix.from(ctm).toFloat32Array(),
      colorSpace._raw(),
      new Float32Array(color),
      alpha,
    );
  }

  public fillText(
    text: Text,
    ctm: MatrixLike,
    colorSpace: ColorSpace,
    color: readonly number[],
    alpha = 1,
  ): void {
    this.requireRaw().fillText(
      text._raw(),
      Matrix.from(ctm).toFloat32Array(),
      colorSpace._raw(),
      new Float32Array(color),
      alpha,
    );
  }

  public fillImage(image: Image, ctm: MatrixLike, alpha = 1, colorParams?: ColorParams): void {
    const owned = colorParams ?? new ColorParams();
    try {
      this.requireRaw().fillImage(image._raw(), Matrix.from(ctm).toFloat32Array(), alpha, owned._raw());
    } finally {
      if (!colorParams) owned.destroy();
    }
  }

  public fillShade(shade: Shade, ctm: MatrixLike, alpha = 1, colorParams?: ColorParams): void {
    const owned = colorParams ?? new ColorParams();
    try {
      this.requireRaw().fillShade(shade._raw(), Matrix.from(ctm).toFloat32Array(), alpha, owned._raw());
    } finally {
      if (!colorParams) owned.destroy();
    }
  }

  public popClip(): void { this.requireRaw().popClip(); }

  public beginGroup(area: RectLike, isolated: boolean, knockout: boolean, blendMode = 0, alpha = 1): void {
    this.requireRaw().beginGroup(Rect.from(area).toFloat32Array(), isolated, knockout, blendMode, alpha);
  }

  public endGroup(): void { this.requireRaw().endGroup(); }

  public close(): void {
    if (this.isOpen) {
      this.requireRaw().close();
    }
  }

  public override destroy(): void {
    if (this.isOpen) {
      try {
        this.requireRaw().close();
      } finally {
        super.destroy();
      }
    }
  }

  /** @internal */
  public _raw(): RawDevice { return this.requireRaw(); }
}

export class DrawDevice extends Device {
  private readonly owner: RawDrawDevice;

  public constructor(pixmap: Pixmap) {
    const owner = new (getWasmModule().DrawDevice)(pixmap._raw());
    super(owner.asDevice());
    this.owner = owner;
  }

  public override destroy(): void {
    try {
      super.destroy();
    } finally {
      this.owner.free();
    }
  }
}

export class DisplayListDevice extends Device {
  private readonly owner: RawDisplayListDevice;

  public constructor(bounds?: RectLike) {
    const arr = bounds ? Rect.from(bounds).toFloat32Array() : new Float32Array();
    const owner = new (getWasmModule().DisplayListDevice)(arr);
    super(owner.asDevice());
    this.owner = owner;
  }

  public finish(): DisplayList {
    return DisplayList._fromRaw(this.owner.finish());
  }

  public override destroy(): void {
    try {
      super.destroy();
    } finally {
      this.owner.free();
    }
  }
}

export class BBoxDevice extends Device {
  private readonly owner: RawBBoxDevice;

  public constructor() {
    const owner = new (getWasmModule().BBoxDevice)();
    super(owner.asDevice());
    this.owner = owner;
  }

  public getRect(): Rect {
    return Rect.from(this.owner.getRect());
  }

  public override destroy(): void {
    try {
      super.destroy();
    } finally {
      this.owner.free();
    }
  }
}

// ---------------------------------------------------------------------------
// Buffer, DisplayList, StructuredText, OutlineIterator
// ---------------------------------------------------------------------------

export class Buffer extends DisposableHandle<RawBuffer> {
  public constructor(initial?: number | Uint8Array) {
    const mod = getWasmModule();
    super(initial instanceof Uint8Array ? mod.Buffer.fromBytes(initial) : new mod.Buffer(initial ?? 0));
  }

  public getLength(): number { return this.requireRaw().getLength(); }
  public get isEmpty(): boolean { return this.requireRaw().isEmpty(); }
  public writeBytes(bytes: Uint8Array): void { this.requireRaw().writeBytes(bytes); }
  public writeLine(line: string): void { this.requireRaw().writeLine(line); }
  public asUint8Array(): Uint8Array { return this.requireRaw().asUint8Array(); }
  public asString(): string { return this.requireRaw().asString(); }

  /** Returns a zero-copy `Uint8Array` view directly into WASM linear memory if exposed. */
  public asUint8ArrayView(): Uint8Array {
    const mem = getWasmMemory();
    if (mem !== null) {
      const raw = this.requireRaw();
      return new Uint8Array(mem.buffer, raw.ptr(), raw.getLength());
    }
    return this.asUint8Array();
  }
}

export class StructuredText extends DisposableHandle<RawStructuredText> {
  private constructor(raw: RawStructuredText) {
    super(raw);
  }

  /** @internal */
  public static _fromRaw(raw: RawStructuredText): StructuredText {
    return new StructuredText(raw);
  }

  public search(needle: string): Quad[][] {
    const groups = JSON.parse(this.requireRaw().searchJson(needle)) as number[][][];
    return groups.map((g) => g.map((q) => Quad.fromArray(q)));
  }

  public highlight(a: Point | [number, number], b: Point | [number, number]): Quad[] {
    const ax = a instanceof Point ? a.x : a[0];
    const ay = a instanceof Point ? a.y : a[1];
    const bx = b instanceof Point ? b.x : b[0];
    const by = b instanceof Point ? b.y : b[1];
    const raw = JSON.parse(this.requireRaw().highlightJson(ax, ay, bx, by)) as number[][];
    return raw.map((q) => Quad.fromArray(q));
  }

  public copy(a: Point | [number, number], b: Point | [number, number], mode = 0): string {
    const ax = a instanceof Point ? a.x : a[0];
    const ay = a instanceof Point ? a.y : a[1];
    const bx = b instanceof Point ? b.x : b[0];
    const by = b instanceof Point ? b.y : b[1];
    return this.requireRaw().copy(ax, ay, bx, by, mode);
  }

  public copyArea(area: RectLike): string {
    const r = Rect.from(area);
    return this.requireRaw().copyArea(r.x0, r.y0, r.x1, r.y1);
  }

  public asText(): string { return this.requireRaw().asText(); }
  public asHTML(): string { return this.requireRaw().asHTML(); }
  public asXHTML(): string { return this.requireRaw().asXHTML(); }
  public asXML(): string { return this.requireRaw().asXML(); }
  public asJSON(): string { return this.requireRaw().asJSON(); }
  public asMarkdown(): string { return this.requireRaw().asMarkdown(); }
  public asCSV(): string { return this.requireRaw().asCSV(); }

  public getBlocks(): StructuredTextBlock[] {
    return parseStextBlocks(JSON.parse(this.requireRaw().walkJson()) as RawStextBlockJson[]);
  }

  public walk(walker: StructuredTextWalker): void {
    walkStextBlocks(this.getBlocks(), walker);
  }
}

export class DisplayList extends DisposableHandle<RawDisplayList> {
  public constructor(mediabox: RectLike = [0, 0, 0, 0]) {
    super(new (getWasmModule().DisplayList)(Rect.from(mediabox).toFloat32Array()));
  }

  /** @internal */
  public static _fromRaw(raw: RawDisplayList): DisplayList {
    const instance = Object.create(DisplayList.prototype) as DisplayList;
    (instance as unknown as { raw: RawDisplayList | null }).raw = raw;
    return instance;
  }

  public getBounds(): Rect { return Rect.from(this.requireRaw().getBounds()); }
  public getEventCount(): number { return this.requireRaw().getEventCount(); }

  public run(device: Device, matrix: MatrixLike = Matrix.identity()): void {
    this.requireRaw().run(device._raw(), Matrix.from(matrix).toFloat32Array());
  }

  public toPixmap(
    matrix: MatrixLike = Matrix.identity(),
    colorSpace?: ColorSpace,
    alpha = false,
  ): Pixmap {
    const cs = colorSpace ?? ColorSpace.DeviceRGB;
    try {
      return Pixmap._fromRaw(
        this.requireRaw().toPixmap(Matrix.from(matrix).toFloat32Array(), cs._raw(), alpha),
      );
    } finally {
      if (!colorSpace) cs.destroy();
    }
  }

  public toStructuredText(options?: string): StructuredText {
    return StructuredText._fromRaw(this.requireRaw().toStructuredText(options));
  }

  /** @internal */
  public _raw(): RawDisplayList { return this.requireRaw(); }
}

export class OutlineIterator extends DisposableHandle<RawOutlineIterator> {
  private constructor(raw: RawOutlineIterator) {
    super(raw);
  }

  /** @internal */
  public static _fromRaw(raw: RawOutlineIterator): OutlineIterator {
    return new OutlineIterator(raw);
  }

  public item(): Outline | null {
    const json = this.requireRaw().itemJson();
    if (!json) return null;
    return parseOutlineNode(JSON.parse(json) as RawOutlineJson);
  }

  public next(): number { return this.requireRaw().next(); }
  public prev(): number { return this.requireRaw().prev(); }
  public up(): number { return this.requireRaw().up(); }
  public down(): number { return this.requireRaw().down(); }

  public insert(item: { title: string; uri?: string; page?: number; isOpen?: boolean }): void {
    this.requireRaw().insert(item.title, item.uri, item.page ?? -1, item.isOpen ?? true);
  }

  public delete(): void {
    this.requireRaw().delete();
  }
}

// ---------------------------------------------------------------------------
// Page, Document, ProgressiveDocument, DocumentWriter
// ---------------------------------------------------------------------------

export class Page extends DisposableHandle<RawPage> {
  protected constructor(raw: RawPage) {
    super(raw);
  }

  /** @internal */
  public static _fromRaw(raw: RawPage): Page {
    return new Page(raw);
  }

  public getBounds(): Rect { return Rect.from(this.requireRaw().getBounds()); }
  public getIndex(): number { return this.requireRaw().getIndex(); }

  public toPixmap(
    matrix: MatrixLike = Matrix.identity(),
    colorSpace?: ColorSpace,
    alpha = false,
    showExtras = true,
  ): Pixmap {
    const cs = colorSpace ?? ColorSpace.DeviceRGB;
    try {
      return Pixmap._fromRaw(
        this.requireRaw().toPixmap(Matrix.from(matrix).toFloat32Array(), cs._raw(), alpha, showExtras),
      );
    } catch (err) {
      return rethrowMappedError(err);
    } finally {
      if (!colorSpace) cs.destroy();
    }
  }

  public toDisplayList(showExtras = true): DisplayList {
    try {
      return DisplayList._fromRaw(this.requireRaw().toDisplayList(showExtras));
    } catch (err) {
      return rethrowMappedError(err);
    }
  }

  public toStructuredText(options?: string): StructuredText {
    try {
      return StructuredText._fromRaw(this.requireRaw().toStructuredText(options));
    } catch (err) {
      return rethrowMappedError(err);
    }
  }

  public run(device: Device, matrix: MatrixLike = Matrix.identity(), showExtras = true): void {
    try {
      this.requireRaw().run(device._raw(), Matrix.from(matrix).toFloat32Array(), showExtras);
    } catch (err) {
      return rethrowMappedError(err);
    }
  }

  public getLinks(): Link[] {
    const raw = JSON.parse(this.requireRaw().getLinksJson()) as Array<{
      bounds: [number, number, number, number];
      target: RawLinkTargetJson;
    }>;
    return raw.map((item) => {
      const target = parseLinkTarget(item.target);
      return { bounds: Rect.from(item.bounds), uri: target.uri ?? "", target };
    });
  }

  public search(needle: string): Quad[][] {
    const groups = JSON.parse(this.requireRaw().searchJson(needle)) as number[][][];
    return groups.map((g) => g.map((q) => Quad.fromArray(q)));
  }

  public asPDF(): PDFPage {
    return PDFPage._fromRaw(this.requireRaw().asPDF());
  }

  /** @internal */
  public _raw(): RawPage { return this.requireRaw(); }
}

export class Document extends DisposableHandle<RawDocument> {
  protected constructor(raw: RawDocument) {
    super(raw);
  }

  /** @internal */
  public static _fromRaw(raw: RawDocument): Document {
    return new Document(raw);
  }

  public static openDocument(bytes: Uint8Array, magic?: string): Document {
    try {
      return new Document(getWasmModule().Document.openDocument(bytes, magic));
    } catch (err) {
      return rethrowMappedError(err);
    }
  }

  public static openProgressive(
    bytes: Uint8Array,
    totalLen: number,
    availableRanges: Uint32Array | readonly number[],
    magic?: string,
  ): Document {
    try {
      const arr = availableRanges instanceof Uint32Array ? availableRanges : new Uint32Array(availableRanges);
      return new Document(getWasmModule().Document.openProgressive(bytes, totalLen, arr, magic));
    } catch (err) {
      return rethrowMappedError(err);
    }
  }

  public needsPassword(): boolean { return this.requireRaw().needsPassword(); }
  public authenticatePassword(password: string): boolean { return this.requireRaw().authenticatePassword(password); }

  public countPages(): number {
    try {
      return this.requireRaw().countPages();
    } catch (err) {
      return rethrowMappedError(err);
    }
  }

  public loadPage(index: number): Page {
    try {
      return Page._fromRaw(this.requireRaw().loadPage(index));
    } catch (err) {
      return rethrowMappedError(err);
    }
  }

  public isReflowable(): boolean { return this.requireRaw().isReflowable(); }
  public layout(width: number, height: number, em: number): void { this.requireRaw().layout(width, height, em); }
  public getMetaData(key: string): string | null { return this.requireRaw().getMetaData(key) ?? null; }
  public isPDF(): boolean { return this.requireRaw().isPDF(); }
  public asPDF(): PDFDocument { return PDFDocument._fromRaw(this.requireRaw().asPDF()); }
  public hasPermission(permission: string): boolean { return this.requireRaw().hasPermission(permission); }

  public loadOutline(): Outline[] {
    const raw = JSON.parse(this.requireRaw().loadOutlineJson()) as RawOutlineJson[];
    return raw.map(parseOutlineNode);
  }

  public outlineIterator(): OutlineIterator {
    return OutlineIterator._fromRaw(this.requireRaw().outlineIterator());
  }

  public getPageLabel(pageIndex: number): string | null {
    return this.requireRaw().getPageLabel(pageIndex) ?? null;
  }

  public searchAll(needle: string, ignoreCase = true, wholeWords = false): SearchHit[] {
    const raw = JSON.parse(this.requireRaw().searchAllJson(needle, ignoreCase, wholeWords)) as Array<{
      page: number;
      quads: number[][];
    }>;
    return raw.map((h) => ({ page: h.page, quads: h.quads.map((q) => Quad.fromArray(q)) }));
  }

  public takeWarnings(): string[] {
    return JSON.parse(this.requireRaw().takeWarningsJson()) as string[];
  }

  public compare(other: Document, dpi = 150): CompareReport {
    const raw = JSON.parse(this.requireRaw().compareJson(other.requireRaw(), dpi)) as {
      equal: boolean;
      page_count_a: number;
      page_count_b: number;
      differing_pages: number[];
    };
    return {
      equal: raw.equal,
      pageCountA: raw.page_count_a,
      pageCountB: raw.page_count_b,
      differingPages: raw.differing_pages,
    };
  }
}

/**
 * Progressive chunked PDF loader that fetches HTTP `Range` chunks on demand whenever
 * {@link TryLaterError} reports a missing byte range.
 */
export class ProgressiveDocument extends DisposableHandle<RawProgressiveDocument> {
  public constructor(totalLength: number, magic?: string) {
    super(new (getWasmModule().ProgressiveDocument)(totalLength, magic));
  }

  public appendRange(offset: number, chunk: Uint8Array): void {
    this.requireRaw().appendRange(offset, chunk);
  }

  public get receivedBytes(): number {
    return this.requireRaw().receivedBytes();
  }

  public get isComplete(): boolean {
    return this.requireRaw().isComplete();
  }

  public tryOpen(): Document {
    try {
      return Document._fromRaw(this.requireRaw().tryOpen());
    } catch (err) {
      return rethrowMappedError(err);
    }
  }

  /**
   * Streams a remote PDF via HTTP `Range` requests, fetching the head/tail first and transparently
   * requesting any additional byte ranges needed to open the document.
   */
  public static async openUrl(
    url: string,
    chunkSize = 65536,
    fetcher: typeof fetch = fetch,
  ): Promise<{ loader: ProgressiveDocument; document: Document }> {
    const head = await fetcher(url, { method: "HEAD" });
    const totalLength = Number(head.headers.get("content-length") ?? "0");
    if (!Number.isFinite(totalLength) || totalLength <= 0) {
      const fullRes = await fetcher(url);
      const bytes = new Uint8Array(await fullRes.arrayBuffer());
      const loader = new ProgressiveDocument(bytes.length, url);
      loader.appendRange(0, bytes);
      return { loader, document: loader.tryOpen() };
    }

    const loader = new ProgressiveDocument(totalLength, url);
    const fetchRange = async (start: number, endExclusive: number): Promise<void> => {
      const clampedStart = Math.max(0, start);
      const clampedEnd = Math.min(totalLength, Math.max(clampedStart + chunkSize, endExclusive));
      const res = await fetcher(url, {
        headers: { Range: `bytes=${clampedStart}-${clampedEnd - 1}` },
      });
      const bytes = new Uint8Array(await res.arrayBuffer());
      loader.appendRange(clampedStart, bytes);
    };

    // Fetch initial header and trailer window (supports linearized and standard xref trailers).
    await fetchRange(0, Math.min(chunkSize, totalLength));
    if (totalLength > chunkSize) {
      await fetchRange(Math.max(0, totalLength - chunkSize), totalLength);
    }

    for (let attempt = 0; attempt < 16; attempt++) {
      try {
        const document = loader.tryOpen();
        return { loader, document };
      } catch (err) {
        if (err instanceof TryLaterError) {
          await fetchRange(err.start, err.end);
          continue;
        }
        loader.destroy();
        throw err;
      }
    }
    loader.destroy();
    throw new Error("Exceeded maximum progressive HTTP range retries while opening PDF");
  }
}

export class DocumentWriter extends DisposableHandle<RawDocumentWriter> {
  public constructor(format: string, options?: string) {
    super(new (getWasmModule().DocumentWriter)(format, options));
  }

  public beginPage(mediabox: RectLike = [0, 0, 595, 842]): Device {
    return Device._fromRaw(this.requireRaw().beginPage(Rect.from(mediabox).toFloat32Array()));
  }

  public endPage(): void {
    this.requireRaw().endPage();
  }

  public addPage(list: DisplayList): void {
    this.requireRaw().addPage(list._raw());
  }

  public close(): Uint8Array {
    return this.requireRaw().close();
  }
}

// ---------------------------------------------------------------------------
// PDFDocument, PDFObject, PDFGraftMap, PDFPage, PDFAnnotation, PDFWidget, Story
// ---------------------------------------------------------------------------

export class PDFObject extends DisposableHandle<RawPDFObject> {
  private constructor(raw: RawPDFObject) {
    super(raw);
  }

  /** @internal */
  public static _fromRaw(raw: RawPDFObject): PDFObject { return new PDFObject(raw); }

  public getKind(): number { return this.requireRaw().getKind(); }
  public isNull(): boolean { return this.getKind() === 0; }
  public isBoolean(): boolean { return this.getKind() === 1; }
  public isInteger(): boolean { return this.getKind() === 2; }
  public isReal(): boolean { return this.getKind() === 3; }
  public isNumber(): boolean { const k = this.getKind(); return k === 2 || k === 3; }
  public isString(): boolean { return this.getKind() === 4; }
  public isName(): boolean { return this.getKind() === 5; }
  public isArray(): boolean { return this.getKind() === 6; }
  public isDictionary(): boolean { const k = this.getKind(); return k === 7 || k === 8; }
  public isStream(): boolean { return this.getKind() === 8; }

  public asNumber(): number { return this.requireRaw().asNumber(); }
  public asString(): string { return this.requireRaw().asString(); }
  public size(): number { return this.requireRaw().size(); }
  public get(key: string | number): PDFObject {
    return new PDFObject(typeof key === "number" ? this.requireRaw().getIndex(key) : this.requireRaw().get(key));
  }
  public put(key: string, value: PDFObject): void { this.requireRaw().put(key, value._raw()); }
  public push(value: PDFObject): void { this.requireRaw().push(value._raw()); }
  public readStream(raw = false): Uint8Array { return this.requireRaw().readStream(raw); }

  /** @internal */
  public _raw(): RawPDFObject { return this.requireRaw(); }
}

export class PDFGraftMap extends DisposableHandle<RawPDFGraftMap> {
  private constructor(raw: RawPDFGraftMap) {
    super(raw);
  }

  /** @internal */
  public static _fromRaw(raw: RawPDFGraftMap): PDFGraftMap { return new PDFGraftMap(raw); }

  public graftPage(dst: PDFDocument, dstAt: number, srcPage: number): void {
    this.requireRaw().graftPage(dst._raw(), dstAt, srcPage);
  }
}

export class PDFAnnotation extends DisposableHandle<RawPDFAnnotation> {
  protected constructor(raw: RawPDFAnnotation) {
    super(raw);
  }

  /** @internal */
  public static _fromRaw(raw: RawPDFAnnotation): PDFAnnotation { return new PDFAnnotation(raw); }

  public getInfo(): AnnotationInfo {
    const m = JSON.parse(this.requireRaw().infoJson()) as RawAnnotJson;
    return parseAnnotInfo(m);
  }

  public getSubtype(): string { return this.getInfo().subtype; }
  public getRect(): Rect { return this.getInfo().rect; }
  public getContents(): string { return this.getInfo().contents; }
  public isWidget(): boolean { return this.requireRaw().isWidget(); }
  public asWidget(): PDFWidget { return PDFWidget._fromRaw(this.requireRaw().asWidget()); }
  public setContents(contents: string): void { this.requireRaw().setContents(contents); }
  public setRect(rect: RectLike): void { this.requireRaw().setRect(Rect.from(rect).toFloat32Array()); }
  public setFlags(flags: number): void { this.requireRaw().setFlags(flags); }
  public setOpacity(opacity: number): void { this.requireRaw().setOpacity(opacity); }
  public setColor(color: readonly number[]): void { this.requireRaw().setColor(new Float32Array(color)); }
  public setBorderWidth(width: number): void { this.requireRaw().setBorderWidth(width); }

  /** @internal */
  public _raw(): RawPDFAnnotation { return this.requireRaw(); }
}

export class PDFWidget extends DisposableHandle<RawPDFWidget> {
  private constructor(raw: RawPDFWidget) {
    super(raw);
  }

  /** @internal */
  public static _fromRaw(raw: RawPDFWidget): PDFWidget { return new PDFWidget(raw); }

  public getInfo(): AnnotationInfo {
    return parseAnnotInfo(JSON.parse(this.requireRaw().infoJson()) as RawAnnotJson);
  }

  public getFieldName(): string | null { return this.getInfo().fieldName; }
  public getFieldType(): string | null { return this.getInfo().fieldType; }
  public getValue(): string { return this.getInfo().fieldValue ?? ""; }
  public isSigned(): boolean { return this.getInfo().isSigned; }
  public setValue(value: string): void { this.requireRaw().setValue(value); }
  public toggle(): boolean { return this.requireRaw().toggle(); }
}

export class PDFPage extends DisposableHandle<RawPDFPage> {
  private constructor(raw: RawPDFPage) {
    super(raw);
  }

  /** @internal */
  public static _fromRaw(raw: RawPDFPage): PDFPage { return new PDFPage(raw); }

  public asPage(): Page { return Page._fromRaw(this.requireRaw().asPage()); }
  public getBounds(): Rect { return Rect.from(this.requireRaw().getBounds()); }

  public toPixmap(
    matrix: MatrixLike = Matrix.identity(),
    colorSpace?: ColorSpace,
    alpha = false,
    showExtras = true,
  ): Pixmap {
    const cs = colorSpace ?? ColorSpace.DeviceRGB;
    try {
      return Pixmap._fromRaw(
        this.requireRaw().toPixmap(Matrix.from(matrix).toFloat32Array(), cs._raw(), alpha, showExtras),
      );
    } finally {
      if (!colorSpace) cs.destroy();
    }
  }

  public toStructuredText(options?: string): StructuredText {
    return StructuredText._fromRaw(this.requireRaw().toStructuredText(options));
  }

  public getAnnotations(): PDFAnnotation[] {
    const count = this.requireRaw().countAnnotations();
    const out: PDFAnnotation[] = [];
    for (let i = 0; i < count; i++) {
      out.push(PDFAnnotation._fromRaw(this.requireRaw().getAnnotation(i)));
    }
    return out;
  }

  public getWidgets(): PDFWidget[] {
    const widgets: PDFWidget[] = [];
    for (const annot of this.getAnnotations()) {
      if (annot.isWidget()) {
        widgets.push(annot.asWidget());
      }
      annot.destroy();
    }
    return widgets;
  }

  public createAnnotation(subtype: string, rect: RectLike = [72, 72, 220, 110]): PDFAnnotation {
    return PDFAnnotation._fromRaw(
      this.requireRaw().createAnnotation(subtype, Rect.from(rect).toFloat32Array()),
    );
  }

  public deleteAnnotation(annot: PDFAnnotation): void {
    this.requireRaw().deleteAnnotation(annot._raw());
    annot.destroy();
  }
}

export class PDFDocument extends DisposableHandle<RawPDFDocument> {
  public constructor(bytes?: Uint8Array) {
    const mod = getWasmModule();
    super(bytes ? mod.PDFDocument.openDocument(bytes) : new mod.PDFDocument());
  }

  /** @internal */
  public static _fromRaw(raw: RawPDFDocument): PDFDocument {
    const instance = Object.create(PDFDocument.prototype) as PDFDocument;
    (instance as unknown as { raw: RawPDFDocument | null }).raw = raw;
    return instance;
  }

  public asDocument(): Document { return Document._fromRaw(this.requireRaw().asDocument()); }
  public countPages(): number { return this.requireRaw().countPages(); }
  public loadPage(index: number): PDFPage { return PDFPage._fromRaw(this.requireRaw().loadPage(index)); }
  public countObjects(): number { return this.requireRaw().countObjects(); }
  public getTrailer(): PDFObject { return PDFObject._fromRaw(this.requireRaw().getTrailer()); }
  public getRoot(): PDFObject { return PDFObject._fromRaw(this.requireRaw().getRoot()); }

  public insertPage(at: number, width = 595, height = 842, rotate = 0): PDFObject {
    return PDFObject._fromRaw(this.requireRaw().insertPage(at, width, height, rotate));
  }

  public deletePage(at: number): void { this.requireRaw().deletePage(at); }
  public rearrangePages(order: readonly number[]): void {
    this.requireRaw().rearrangePages(new Uint32Array(order));
  }

  public saveToBuffer(options = ""): Uint8Array { return this.requireRaw().saveToBuffer(options); }
  public newNull(): PDFObject { return PDFObject._fromRaw(this.requireRaw().newNull()); }
  public newBoolean(v: boolean): PDFObject { return PDFObject._fromRaw(this.requireRaw().newBoolean(v)); }
  public newInteger(v: number): PDFObject { return PDFObject._fromRaw(this.requireRaw().newInteger(v)); }
  public newReal(v: number): PDFObject { return PDFObject._fromRaw(this.requireRaw().newReal(v)); }
  public newString(v: string): PDFObject { return PDFObject._fromRaw(this.requireRaw().newString(v)); }
  public newName(v: string): PDFObject { return PDFObject._fromRaw(this.requireRaw().newName(v)); }
  public newArray(): PDFObject { return PDFObject._fromRaw(this.requireRaw().newArray()); }
  public newDictionary(): PDFObject { return PDFObject._fromRaw(this.requireRaw().newDictionary()); }
  public addObject(obj: PDFObject): PDFObject { return PDFObject._fromRaw(this.requireRaw().addObject(obj._raw())); }
  public addStream(data: Uint8Array, dict: PDFObject): PDFObject {
    return PDFObject._fromRaw(this.requireRaw().addStream(data, dict._raw()));
  }
  public newGraftMap(): PDFGraftMap { return PDFGraftMap._fromRaw(this.requireRaw().newGraftMap()); }

  public canUndo(): boolean { return this.requireRaw().canUndo(); }
  public canRedo(): boolean { return this.requireRaw().canRedo(); }
  public undo(): boolean { return this.requireRaw().undo(); }
  public redo(): boolean { return this.requireRaw().redo(); }
  public hasUnsavedChanges(): boolean { return this.requireRaw().hasUnsavedChanges(); }
  public bake(bakeAnnots = true, bakeWidgets = true): void { this.requireRaw().bake(bakeAnnots, bakeWidgets); }
  public applyRedactions(blackBoxes = true): void { this.requireRaw().applyRedactions(blackBoxes); }
  public sanitize(): void { this.requireRaw().processContents(0); }
  public outlineText(): void { this.requireRaw().processContents(1); }
  public recolor(target: "gray" | "rgb" | "cmyk"): void {
    const mode = target === "gray" ? 2 : target === "cmyk" ? 4 : 3;
    this.requireRaw().processContents(mode);
  }
  public exportXfdf(): string { return this.requireRaw().exportXfdf(); }
  public importXfdf(xml: string): void { this.requireRaw().importXfdf(xml); }

  public attachFile(
    filename: string,
    data: Uint8Array,
    opts?: { description?: string; mimeType?: string; relationship?: string },
  ): void {
    this.requireRaw().attachFile(filename, opts?.description, opts?.mimeType, opts?.relationship, data);
  }

  public validate(opts?: { pdfA?: string; pdfUa?: string }): ValidationReport {
    return JSON.parse(this.requireRaw().validateJson(opts?.pdfA, opts?.pdfUa)) as ValidationReport;
  }

  /** @internal */
  public _raw(): RawPDFDocument { return this.requireRaw(); }
}

export class Story extends DisposableHandle<RawStory> {
  public constructor(html: string, userCss?: string, em = 12) {
    super(new (getWasmModule().Story)(html, userCss, em));
  }

  public place(where: RectLike): StoryPlacement {
    const res = this.requireRaw().place(Rect.from(where).toFloat32Array());
    return {
      more: (res[0] ?? 0) > 0.5,
      filled: new Rect(res[1] ?? 0, res[2] ?? 0, res[3] ?? 0, res[4] ?? 0),
      scale: res[5] ?? 1,
    };
  }

  public placeFitted(where: RectLike, fitMode: "scale" | "width" | "height", least: number, most: number): StoryPlacement {
    const code = fitMode === "width" ? 1 : fitMode === "height" ? 2 : 0;
    const res = this.requireRaw().placeFitted(Rect.from(where).toFloat32Array(), code, least, most);
    return {
      more: (res[0] ?? 0) > 0.5,
      filled: new Rect(res[1] ?? 0, res[2] ?? 0, res[3] ?? 0, res[4] ?? 0),
      scale: res[5] ?? 1,
    };
  }

  public draw(device: Device, matrix: MatrixLike = Matrix.identity()): void {
    this.requireRaw().draw(device._raw(), Matrix.from(matrix).toFloat32Array());
  }

  public advance(): boolean { return this.requireRaw().advance(); }
  public reset(): void { this.requireRaw().reset(); }

  public appendBodyElement(tag: string, text?: string, styleProp?: string, styleVal?: string): void {
    this.requireRaw().appendBodyElement(tag, text, styleProp, styleVal);
  }
}

// ---------------------------------------------------------------------------
// Barcode & OcrEngine
// ---------------------------------------------------------------------------

export const Barcode = {
  encodeToPixmap(format: string, payload: string, scale = 4): Pixmap {
    return Pixmap._fromRaw(getWasmModule().Barcode.encodeToPixmap(format, payload, scale));
  },

  encodeToSvg(format: string, payload: string, scale = 4): string {
    return getWasmModule().Barcode.encodeToSvg(format, payload, scale);
  },

  decodePixmap(pixmap: Pixmap): DecodedBarcode[] {
    return parseDecodedBarcodes(getWasmModule().Barcode.decodePixmapJson(pixmap._raw()));
  },

  decodePage(page: Page): DecodedBarcode[] {
    return parseDecodedBarcodes(getWasmModule().Barcode.decodePageJson(page._raw()));
  },
};

export class OcrEngine extends DisposableHandle<RawOcrEngine> {
  public constructor() {
    super(new (getWasmModule().OcrEngine)());
  }

  public recognize(pixmap: Pixmap, language = "eng"): OcrResult {
    const raw = JSON.parse(this.requireRaw().recognizePixmapJson(pixmap._raw(), language)) as {
      text: string;
      mean_confidence: number;
      skew_degrees: number;
      words: Array<{ text: string; bounds: [number, number, number, number]; confidence: number }>;
    };
    return {
      text: raw.text,
      meanConfidence: raw.mean_confidence,
      skewDegrees: raw.skew_degrees,
      words: raw.words.map((w) => ({
        text: w.text,
        bounds: Rect.from(w.bounds),
        confidence: w.confidence,
      })),
    };
  }
}

// ---------------------------------------------------------------------------
// Internal JSON mappers
// ---------------------------------------------------------------------------

interface RawLinkTargetJson {
  kind: string;
  uri: string | null;
  page: number | null;
  view: string | null;
  x: number | null;
  y: number | null;
  zoom: number | null;
  area: [number, number, number, number] | null;
}

interface RawOutlineJson {
  title: string;
  open: boolean;
  target: RawLinkTargetJson | null;
  children: RawOutlineJson[];
}

interface RawAnnotJson {
  subtype: string;
  rect: [number, number, number, number];
  contents: string;
  flags: number;
  opacity: number;
  color: number[];
  interior_color: number[];
  is_widget: boolean;
  field_name: string | null;
  field_type: string | null;
  field_value: string | null;
  is_signed: boolean;
}

interface RawStextBlockJson {
  kind: "text" | "image" | "table" | "structure" | "vector";
  bbox: [number, number, number, number];
  lines: Array<{
    bbox: [number, number, number, number];
    wmode: number;
    dir: [number, number];
    chars: Array<{
      c: number;
      origin: [number, number];
      quad: number[];
      size: number;
      argb: number;
      font_name: string;
      bidi: number;
    }>;
  }>;
  structure_name: string | null;
  children: RawStextBlockJson[];
}

function parseLinkTarget(t: RawLinkTargetJson): LinkTarget {
  return {
    kind: t.kind,
    uri: t.uri,
    page: t.page,
    view: t.view,
    x: t.x,
    y: t.y,
    zoom: t.zoom,
    area: t.area ? Rect.from(t.area) : null,
  };
}

function parseOutlineNode(o: RawOutlineJson): Outline {
  const target = o.target ? parseLinkTarget(o.target) : null;
  return {
    title: o.title,
    open: o.open,
    uri: target?.uri ?? null,
    target,
    down: o.children.map(parseOutlineNode),
  };
}

function parseAnnotInfo(m: RawAnnotJson): AnnotationInfo {
  return {
    subtype: m.subtype,
    rect: Rect.from(m.rect),
    contents: m.contents,
    flags: m.flags,
    opacity: m.opacity,
    color: m.color,
    interiorColor: m.interior_color,
    isWidget: m.is_widget,
    fieldName: m.field_name,
    fieldType: m.field_type,
    fieldValue: m.field_value,
    isSigned: m.is_signed,
  };
}

function parseStextBlocks(raw: RawStextBlockJson[]): StructuredTextBlock[] {
  return raw.map((b) => ({
    kind: b.kind,
    bbox: Rect.from(b.bbox),
    structureName: b.structure_name,
    lines: b.lines.map<StructuredTextLine>((l) => ({
      bbox: Rect.from(l.bbox),
      wmode: l.wmode,
      dir: new Point(l.dir[0] ?? 1, l.dir[1] ?? 0),
      chars: l.chars.map<StructuredTextChar>((c) => ({
        c: c.c,
        origin: new Point(c.origin[0] ?? 0, c.origin[1] ?? 0),
        quad: Quad.fromArray(c.quad),
        size: c.size,
        argb: c.argb,
        fontName: c.font_name,
        bidi: c.bidi,
      })),
    })),
    children: parseStextBlocks(b.children),
  }));
}

function walkStextBlocks(blocks: StructuredTextBlock[], walker: StructuredTextWalker): void {
  for (const b of blocks) {
    if (b.kind === "text") {
      walker.beginTextBlock?.(b.bbox);
      for (const line of b.lines) {
        walker.beginLine?.(line.bbox, line.wmode, line.dir);
        for (const ch of line.chars) {
          walker.onChar(ch.c, ch.origin, ch.fontName, ch.size, ch.quad, ch.argb, ch.bidi);
        }
        walker.endLine?.();
      }
      walker.endTextBlock?.();
    } else if (b.kind === "image") {
      walker.onImageBlock?.(b.bbox);
    } else if (b.kind === "structure") {
      walker.beginStructure?.(b.structureName ?? "", b.bbox);
      walkStextBlocks(b.children, walker);
      walker.endStructure?.();
    } else {
      walkStextBlocks(b.children, walker);
    }
  }
}

function parseDecodedBarcodes(json: string): DecodedBarcode[] {
  const raw = JSON.parse(json) as Array<{
    format: string;
    text: string;
    quad: number[];
    orientation_degrees: number;
    errors_corrected: number;
  }>;
  return raw.map((b) => ({
    format: b.format,
    text: b.text,
    quad: Quad.fromArray(b.quad),
    orientationDegrees: b.orientation_degrees,
    errorsCorrected: b.errors_corrected,
  }));
}
