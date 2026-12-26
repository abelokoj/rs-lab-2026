/**
 * Ergonomic TypeScript bindings for `@rupdf/wasm`.
 *
 * Exposes all 28+ WebAssembly classes (`Cookie`, `Archive`, `ColorParams`, `ColorSpace`, `Pixmap`,
 * `Font`, `Image`, `Shade`, `StrokeState`, `Path`, `Text`, `Device`, `DrawDevice`,
 * `DisplayListDevice`, `BBoxDevice`, `Buffer`, `StructuredText`, `DisplayList`, `OutlineIterator`,
 * `Link`, `Page`, `Document`, `ProgressiveDocument`, `DocumentWriter`, `PDFObject`, `PDFGraftMap`,
 * `PDFAnnotation`, `PDFWidget`, `PDFPage`, `PDFDocument`, `Story`, `Barcode`, `OcrEngine`, and
 * `RenderPool`) plus `Point`, `Matrix`, `Rect`, and `Quad`.
 *
 * Every WASM-backed class supports both explicit `destroy()` and TypeScript 5.2+ `using` blocks
 * via `[Symbol.dispose]()`.
 */

import {
  AnnotationBorder,
  AnnotationFilespecInfo,
  AnnotationInfo,
  AnnotationReviewInfo,
  AuditReport,
  CompareReport,
  DecodedBarcode,
  DefaultAppearanceInfo,
  DisposableHandle,
  EmbeddedFileInfo,
  InvoiceInfo,
  LayerInfo,
  LinkInfo,
  LinkTarget,
  Matrix,
  MatrixLike,
  OcrResult,
  OcrWordInput,
  Outline,
  OutlineInput,
  PageBoxName,
  PathSegment,
  Point,
  PointLike,
  Quad,
  QuadLike,
  RawArchive,
  RawBBoxDevice,
  RawBuffer,
  RawColorSpace,
  RawCookie,
  RawDevice,
  RawDisplayList,
  RawDisplayListDevice,
  RawDocument,
  RawDocumentWriter,
  RawDrawDevice,
  RawFont,
  RawImage,
  RawLink,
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
  SignatureReport,
  SnappedSelection,
  StoryPlacement,
  StructuredTextBlock,
  StructuredTextChar,
  StructuredTextLine,
  StructuredTextWalker,
  TextGlyphInfo,
  TextWidgetLayout,
  TryLaterError,
  ValidationReport,
  WasmBindingsModule,
  WidgetOption,
  WidgetSignatureCheck,
  rethrowMappedError,
} from "./types.js";

export * from "./types.js";
export { RenderPool } from "./pool.js";
export type { RenderPageRequest, RenderPageResult, RenderPoolOptions } from "./pool.js";

const DISPOSE_SYMBOL: typeof Symbol.dispose =
  typeof Symbol.dispose === "symbol"
    ? Symbol.dispose
    : (Symbol.for("Symbol.dispose") as unknown as typeof Symbol.dispose);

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
// Cookie & Archive
// ---------------------------------------------------------------------------

/** Cooperative cancellation token for long-running render, search, and bake operations. */
export class Cookie extends DisposableHandle<RawCookie> {
  public constructor() {
    super(new (getWasmModule().Cookie)());
  }

  public abort(): void {
    this.requireRaw().abort();
  }

  public isAborted(): boolean {
    return this.requireRaw().isAborted();
  }

  /** @internal */
  public _raw(): RawCookie {
    return this.requireRaw();
  }
}

/** In-memory archive container (`ZIP`, `TAR`, `CFB`, `RAR`, or virtual file map). */
export class Archive extends DisposableHandle<RawArchive> {
  public constructor(bytes?: Uint8Array) {
    const mod = getWasmModule();
    super(bytes ? mod.Archive.fromBytes(bytes) : new mod.Archive());
  }

  public static fromBytes(bytes: Uint8Array): Archive {
    return new Archive(bytes);
  }

  public countEntries(): number {
    return this.requireRaw().countEntries();
  }

  public listEntries(): string[] {
    return JSON.parse(this.requireRaw().listEntriesJson()) as string[];
  }

  public hasEntry(name: string): boolean {
    return this.requireRaw().hasEntry(name);
  }

  public readEntry(name: string): Uint8Array {
    return this.requireRaw().readEntry(name);
  }

  public readText(name: string): string {
    return new TextDecoder().decode(this.readEntry(name));
  }

  public addEntry(name: string, data: Uint8Array | string): void {
    const bytes = typeof data === "string" ? new TextEncoder().encode(data) : data;
    this.requireRaw().addEntry(name, bytes);
  }

  /** @internal */
  public _raw(): RawArchive {
    return this.requireRaw();
  }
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

  public getRenderingIntent(): number {
    return this.requireRaw().renderingIntent();
  }

  public getBlackPointCompensation(): boolean {
    return this.requireRaw().blackPoint();
  }

  public getOverprint(): number {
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

  /** @internal */
  public static _fromRaw(raw: RawColorSpace): ColorSpace {
    return new ColorSpace(raw);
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

  public isSubtractive(): boolean {
    const n = this.getName();
    return n === "DeviceCMYK" || n === "Separation" || n === "DeviceN";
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

  public clearWithValue(value: number): void {
    this.requireRaw().clearWithValue(value);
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

  public getColorSpace(): ColorSpace {
    return ColorSpace._fromRaw(this.requireRaw().getColorSpace());
  }

  public getXResolution(): number { return this.requireRaw().getXResolution(); }
  public getYResolution(): number { return this.requireRaw().getYResolution(); }
  public getResolution(): [number, number] {
    const res = this.requireRaw().getResolution();
    return [res[0] ?? 72, res[1] ?? 72];
  }

  public setResolution(xres: number, yres: number = xres): void {
    this.requireRaw().setResolution(xres, yres);
  }

  public getSample(x: number, y: number, channel: number): number {
    return this.requireRaw().getSample(x, y, channel);
  }

  public setSample(x: number, y: number, channel: number, value: number): void {
    this.requireRaw().setSample(x, y, channel, value);
  }

  public getPixel(x: number, y: number): number[] {
    return Array.from(this.requireRaw().getPixel(x, y));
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

  public deskew(): Pixmap {
    return Pixmap._fromRaw(this.requireRaw().deskew());
  }

  public autowarp(): Pixmap | null {
    const warped = this.requireRaw().autowarp();
    return warped ? Pixmap._fromRaw(warped) : null;
  }

  public scale(dstWidth: number, dstHeight: number): Pixmap {
    return Pixmap._fromRaw(this.requireRaw().scale(dstWidth, dstHeight));
  }

  public subsample(shift: number): Pixmap {
    return Pixmap._fromRaw(this.requireRaw().subsample(shift));
  }

  public crop(area: RectLike): Pixmap {
    const r = Rect.from(area);
    return Pixmap._fromRaw(
      this.requireRaw().crop(Math.trunc(r.x0), Math.trunc(r.y0), Math.trunc(r.x1), Math.trunc(r.y1)),
    );
  }

  public toOpaque(): Pixmap {
    return Pixmap._fromRaw(this.requireRaw().toOpaque());
  }

  public convertToColorSpace(colorSpace: ColorSpace, alpha = this.getAlpha()): Pixmap {
    return Pixmap._fromRaw(this.requireRaw().convertToColorSpace(colorSpace._raw(), alpha));
  }

  public asPNG(): Uint8Array { return this.requireRaw().asPNG(); }
  public asJPEG(quality = 85): Uint8Array { return this.requireRaw().asJPEG(quality); }
  public asPAM(): Uint8Array { return this.requireRaw().asPAM(); }
  public asPNM(): Uint8Array { return this.requireRaw().asPNM(); }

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
  public isFixedPitch(): boolean { return this.requireRaw().isMonospace(); }
  public getGlyphCount(): number { return this.requireRaw().getGlyphCount(); }
  public getBBox(): Rect { return Rect.from(this.requireRaw().getBBox()); }
  public encodeCharacter(unicode: number): number { return this.requireRaw().encodeCharacter(unicode); }
  public advanceGlyph(glyphId: number, vertical = false): number {
    return this.requireRaw().advanceGlyph(glyphId, vertical);
  }
  public measureText(text: string, fontSize = 12): number {
    return this.requireRaw().measureText(text, fontSize);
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
  public getNumberOfComponents(): number { return this.requireRaw().getNumberOfComponents(); }
  public getColorSpace(): ColorSpace { return ColorSpace._fromRaw(this.requireRaw().getColorSpace()); }
  public getMask(): boolean { return this.requireRaw().getMask(); }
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

  public getLineWidth(): number { return this.requireRaw().getLineWidth(); }
  public getStartCap(): number { return this.requireRaw().getStartCap(); }
  public getDashCap(): number { return this.requireRaw().getDashCap(); }
  public getEndCap(): number { return this.requireRaw().getEndCap(); }
  public getLineJoin(): number { return this.requireRaw().getLineJoin(); }
  public getMiterLimit(): number { return this.requireRaw().getMiterLimit(); }
  public getDashPhase(): number { return this.requireRaw().getDashPhase(); }
  public getDashes(): number[] { return Array.from(this.requireRaw().getDashes()); }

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

  public walk(visitor: {
    moveTo(x: number, y: number): void;
    lineTo(x: number, y: number): void;
    curveTo(cx1: number, cy1: number, cx2: number, cy2: number, ex: number, ey: number): void;
    closePath(): void;
  }): void {
    for (const seg of this.getSegments()) {
      if (seg.op === "M") visitor.moveTo(seg.coords[0] ?? 0, seg.coords[1] ?? 0);
      else if (seg.op === "L") visitor.lineTo(seg.coords[0] ?? 0, seg.coords[1] ?? 0);
      else if (seg.op === "C") {
        visitor.curveTo(
          seg.coords[0] ?? 0,
          seg.coords[1] ?? 0,
          seg.coords[2] ?? 0,
          seg.coords[3] ?? 0,
          seg.coords[4] ?? 0,
          seg.coords[5] ?? 0,
        );
      } else {
        visitor.closePath();
      }
    }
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

  public walk(visitor: { showGlyph(fontName: string, matrix: Matrix, glyph: number, unicode: number, wmode: number): void }): void {
    for (const g of this.getGlyphs()) {
      visitor.showGlyph(g.fontName, g.matrix, g.glyph, g.unicode, g.wmode);
    }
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

  public clipPath(path: Path, evenOdd: boolean, ctm: MatrixLike = Matrix.identity()): void {
    this.requireRaw().clipPath(path._raw(), evenOdd, Matrix.from(ctm).toFloat32Array());
  }

  public clipStrokePath(path: Path, stroke: StrokeState, ctm: MatrixLike = Matrix.identity()): void {
    this.requireRaw().clipStrokePath(path._raw(), stroke._raw(), Matrix.from(ctm).toFloat32Array());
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

  public strokeText(
    text: Text,
    stroke: StrokeState,
    ctm: MatrixLike,
    colorSpace: ColorSpace,
    color: readonly number[],
    alpha = 1,
  ): void {
    this.requireRaw().strokeText(
      text._raw(),
      stroke._raw(),
      Matrix.from(ctm).toFloat32Array(),
      colorSpace._raw(),
      new Float32Array(color),
      alpha,
    );
  }

  public clipText(text: Text, ctm: MatrixLike = Matrix.identity()): void {
    this.requireRaw().clipText(text._raw(), Matrix.from(ctm).toFloat32Array());
  }

  public clipStrokeText(text: Text, stroke: StrokeState, ctm: MatrixLike = Matrix.identity()): void {
    this.requireRaw().clipStrokeText(text._raw(), stroke._raw(), Matrix.from(ctm).toFloat32Array());
  }

  public ignoreText(text: Text, ctm: MatrixLike = Matrix.identity()): void {
    this.requireRaw().ignoreText(text._raw(), Matrix.from(ctm).toFloat32Array());
  }

  public fillShade(shade: Shade, ctm: MatrixLike, alpha = 1, colorParams?: ColorParams): void {
    const owned = colorParams ?? new ColorParams();
    try {
      this.requireRaw().fillShade(shade._raw(), Matrix.from(ctm).toFloat32Array(), alpha, owned._raw());
    } finally {
      if (!colorParams) owned.destroy();
    }
  }

  public fillImage(image: Image, ctm: MatrixLike, alpha = 1, colorParams?: ColorParams): void {
    const owned = colorParams ?? new ColorParams();
    try {
      this.requireRaw().fillImage(image._raw(), Matrix.from(ctm).toFloat32Array(), alpha, owned._raw());
    } finally {
      if (!colorParams) owned.destroy();
    }
  }

  public fillImageMask(
    image: Image,
    ctm: MatrixLike,
    colorSpace: ColorSpace,
    color: readonly number[],
    alpha = 1,
  ): void {
    this.requireRaw().fillImageMask(
      image._raw(),
      Matrix.from(ctm).toFloat32Array(),
      colorSpace._raw(),
      new Float32Array(color),
      alpha,
    );
  }

  public clipImageMask(image: Image, ctm: MatrixLike = Matrix.identity()): void {
    this.requireRaw().clipImageMask(image._raw(), Matrix.from(ctm).toFloat32Array());
  }

  public popClip(): void { this.requireRaw().popClip(); }

  public beginMask(
    area: RectLike,
    luminosity: boolean,
    colorSpace?: ColorSpace,
    background: readonly number[] = [],
  ): void {
    this.requireRaw().beginMask(
      Rect.from(area).toFloat32Array(),
      luminosity,
      colorSpace?._raw(),
      new Float32Array(background),
    );
  }

  public endMask(): void { this.requireRaw().endMask(); }

  public beginGroup(area: RectLike, isolated: boolean, knockout: boolean, blendMode = 0, alpha = 1): void {
    this.requireRaw().beginGroup(Rect.from(area).toFloat32Array(), isolated, knockout, blendMode, alpha);
  }

  public endGroup(): void { this.requireRaw().endGroup(); }

  public beginTile(
    view: RectLike,
    bbox: RectLike,
    xstep: number,
    ystep: number,
    ctm: MatrixLike = Matrix.identity(),
    id = 0,
  ): void {
    this.requireRaw().beginTile(
      Rect.from(view).toFloat32Array(),
      Rect.from(bbox).toFloat32Array(),
      xstep,
      ystep,
      Matrix.from(ctm).toFloat32Array(),
      id,
    );
  }

  public endTile(): void { this.requireRaw().endTile(); }

  public beginLayer(name: string): void { this.requireRaw().beginLayer(name); }
  public endLayer(): void { this.requireRaw().endLayer(); }

  public beginStructure(standard: string, raw = standard, index = 0): void {
    this.requireRaw().beginStructure(standard, raw, index);
  }

  public endStructure(): void { this.requireRaw().endStructure(); }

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
// Buffer, StructuredText, DisplayList, OutlineIterator, Link
// ---------------------------------------------------------------------------

export class Buffer extends DisposableHandle<RawBuffer> {
  public constructor(initial?: number | Uint8Array | string) {
    const mod = getWasmModule();
    const initBytes =
      typeof initial === "string"
        ? new TextEncoder().encode(initial)
        : initial instanceof Uint8Array
          ? initial
          : null;
    super(
      initBytes !== null
        ? mod.Buffer.fromBytes(initBytes)
        : new mod.Buffer(typeof initial === "number" ? initial : 0),
    );
  }

  public getLength(): number { return this.requireRaw().getLength(); }
  public get isEmpty(): boolean { return this.requireRaw().isEmpty(); }
  public writeBytes(bytes: Uint8Array): void { this.requireRaw().writeBytes(bytes); }
  public writeLine(line: string): void { this.requireRaw().writeLine(line); }
  public writeByte(byte: number): void { this.requireRaw().writeByte(byte & 0xff); }
  public readByte(index: number): number { return this.requireRaw().readByte(index); }
  public truncate(len: number): void { this.requireRaw().truncate(len); }
  public clear(): void { this.requireRaw().clear(); }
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
  public static readonly SELECT_CHARS = 0;
  public static readonly SELECT_WORDS = 1;
  public static readonly SELECT_LINES = 2;
  public static readonly SELECT_BLOCKS = 3;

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

  public highlight(a: PointLike, b: PointLike): Quad[] {
    const pa = Point.from(a);
    const pb = Point.from(b);
    const raw = JSON.parse(this.requireRaw().highlightJson(pa.x, pa.y, pb.x, pb.y)) as number[][];
    return raw.map((q) => Quad.fromArray(q));
  }

  public copy(a: PointLike, b: PointLike, mode = 0): string {
    const pa = Point.from(a);
    const pb = Point.from(b);
    return this.requireRaw().copy(pa.x, pa.y, pb.x, pb.y, mode);
  }

  public copyArea(area: RectLike): string {
    const r = Rect.from(area);
    return this.requireRaw().copyArea(r.x0, r.y0, r.x1, r.y1);
  }

  public snapSelection(a: PointLike, b: PointLike, mode = 0): SnappedSelection {
    const pa = Point.from(a);
    const pb = Point.from(b);
    return parseSnappedSelection(this.requireRaw().snapSelectionJson(pa.x, pa.y, pb.x, pb.y, mode));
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

  public update(item: { title: string; uri?: string; page?: number; isOpen?: boolean }): void {
    this.delete();
    this.insert(item);
  }

  public delete(): void {
    this.requireRaw().delete();
  }
}

/**
 * Interactive hyperlink handle supporting bounds/URI inspection, destination resolution, in-place
 * mutation on PDF pages, and conversion to a {@link PDFObject}.
 */
export class Link implements LinkInfo, Disposable {
  private rawLink: RawLink | null;
  private cachedBounds: Rect;
  private cachedUri: string;
  private cachedTarget: LinkTarget;

  private constructor(raw: RawLink | null, bounds: Rect, uri: string, target: LinkTarget) {
    this.rawLink = raw;
    this.cachedBounds = bounds;
    this.cachedUri = uri;
    this.cachedTarget = target;
  }

  /** @internal */
  public static _fromRaw(raw: RawLink): Link {
    const bounds = Rect.from(raw.getBounds());
    const uri = raw.getURI();
    const target = parseLinkTarget(JSON.parse(raw.resolveJson()) as RawLinkTargetJson);
    return new Link(raw, bounds, uri, target);
  }

  /** @internal */
  public static _fromJson(bounds: Rect, target: LinkTarget): Link {
    return new Link(null, bounds, target.uri ?? "", target);
  }

  public get isOpen(): boolean {
    return this.rawLink !== null;
  }

  public get bounds(): Rect {
    return this.getBounds();
  }

  public get uri(): string {
    return this.getURI();
  }

  public get target(): LinkTarget {
    if (this.rawLink !== null) {
      this.cachedTarget = parseLinkTarget(JSON.parse(this.rawLink.resolveJson()) as RawLinkTargetJson);
    }
    return this.cachedTarget;
  }

  public getBounds(): Rect {
    if (this.rawLink !== null) {
      this.cachedBounds = Rect.from(this.rawLink.getBounds());
    }
    return this.cachedBounds;
  }

  public getURI(): string {
    if (this.rawLink !== null) {
      this.cachedUri = this.rawLink.getURI();
    }
    return this.cachedUri;
  }

  public isExternal(): boolean {
    if (this.rawLink !== null) {
      return this.rawLink.isExternal();
    }
    return this.cachedTarget.kind !== "internal" && this.cachedTarget.kind !== "named" && !this.cachedUri.startsWith("#");
  }

  /** Resolves internal destinations to a 0-based page index, or `-1` for external links. */
  public resolve(): number {
    if (this.rawLink !== null) {
      return this.rawLink.resolvePage();
    }
    return this.cachedTarget.page ?? -1;
  }

  /** Returns full parsed {@link LinkTarget} details. */
  public resolveTarget(): LinkTarget {
    return this.target;
  }

  public setBounds(bounds: RectLike): void {
    const r = Rect.from(bounds);
    this.cachedBounds = r;
    if (this.rawLink !== null) {
      this.rawLink.setBounds(r.toFloat32Array());
    }
  }

  public setURI(uri: string): void {
    this.cachedUri = uri;
    if (this.rawLink !== null) {
      this.rawLink.setURI(uri);
      this.cachedTarget = parseLinkTarget(JSON.parse(this.rawLink.resolveJson()) as RawLinkTargetJson);
    } else {
      this.cachedTarget = { ...this.cachedTarget, uri };
    }
  }

  public toObject(): PDFObject {
    if (this.rawLink === null) {
      throw new Error("Link is not attached to a PDF document");
    }
    return PDFObject._fromRaw(this.rawLink.toObject());
  }

  public destroy(): void {
    if (this.rawLink !== null) {
      const handle = this.rawLink;
      this.rawLink = null;
      handle.free();
    }
  }

  public [DISPOSE_SYMBOL](): void {
    this.destroy();
  }

  /** @internal */
  public _raw(): RawLink {
    if (this.rawLink === null) {
      throw new Error("Link is not backed by a live WASM handle");
    }
    return this.rawLink;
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
  public getTransform(): Matrix { return Matrix.from(this.requireRaw().getTransform()); }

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

  public runPageContents(device: Device, matrix: MatrixLike = Matrix.identity()): void {
    try {
      this.requireRaw().runPageContents(device._raw(), Matrix.from(matrix).toFloat32Array());
    } catch (err) {
      return rethrowMappedError(err);
    }
  }

  public runPageAnnots(device: Device, matrix: MatrixLike = Matrix.identity()): void {
    try {
      this.requireRaw().runPageAnnots(device._raw(), Matrix.from(matrix).toFloat32Array());
    } catch (err) {
      return rethrowMappedError(err);
    }
  }

  public runPageWidgets(device: Device, matrix: MatrixLike = Matrix.identity()): void {
    try {
      this.requireRaw().runPageWidgets(device._raw(), Matrix.from(matrix).toFloat32Array());
    } catch (err) {
      return rethrowMappedError(err);
    }
  }

  public getLinks(): Link[] {
    try {
      const pdfPage = this.asPDF();
      try {
        return pdfPage.getLinks();
      } finally {
        pdfPage.destroy();
      }
    } catch {
      const raw = JSON.parse(this.requireRaw().getLinksJson()) as Array<{
        bounds: [number, number, number, number];
        target: RawLinkTargetJson;
      }>;
      return raw.map((item) => Link._fromJson(Rect.from(item.bounds), parseLinkTarget(item.target)));
    }
  }

  public createLink(bounds: RectLike, uri: string): Link {
    return Link._fromRaw(this.requireRaw().createLink(Rect.from(bounds).toFloat32Array(), uri));
  }

  public deleteLink(link: Link): void {
    this.requireRaw().deleteLink(link._raw());
    link.destroy();
  }

  public search(needle: string): Quad[][] {
    const groups = JSON.parse(this.requireRaw().searchJson(needle)) as number[][][];
    return groups.map((g) => g.map((q) => Quad.fromArray(q)));
  }

  public snapSelection(a: PointLike, b: PointLike, mode = 0): SnappedSelection {
    const pa = Point.from(a);
    const pb = Point.from(b);
    return parseSnappedSelection(this.requireRaw().snapSelectionJson(pa.x, pa.y, pb.x, pb.y, mode));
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

  public static openDocument(bytes: Uint8Array | ArrayBuffer, magic?: string): Document {
    try {
      const view = bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes);
      return new Document(getWasmModule().Document.openDocument(view, magic));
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
  public isEncrypted(): boolean { return this.requireRaw().isEncrypted(); }
  public isUnencryptedPDF(): boolean { return this.requireRaw().isUnencryptedPDF(); }
  public getFormat(): string { return this.requireRaw().getFormat(); }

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

  public findPageNumber(pageIndexOrUri: number | string): number {
    if (typeof pageIndexOrUri === "number") {
      const total = this.countPages();
      return pageIndexOrUri >= 0 && pageIndexOrUri < total ? pageIndexOrUri : -1;
    }
    return this.resolveLink(pageIndexOrUri);
  }

  public makeBookmark(pageIndex: number): number {
    return this.requireRaw().makeBookmark(pageIndex);
  }

  public findBookmark(bookmark: number): number {
    return this.requireRaw().findBookmark(bookmark);
  }

  public isReflowable(): boolean { return this.requireRaw().isReflowable(); }
  public layout(width: number, height: number, em = 12): void { this.requireRaw().layout(width, height, em); }
  public getMetaData(key: string): string | null { return this.requireRaw().getMetaData(key) ?? null; }
  public setMetaData(key: string, value?: string | null): void {
    this.requireRaw().setMetaData(key, value ?? undefined);
  }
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

  public resolveLink(uri: string | Link): number {
    if (uri instanceof Link) {
      return uri.resolve();
    }
    return this.requireRaw().resolveLink(uri);
  }

  public search(pageIndex: number, needle: string): Quad[][] {
    const page = this.loadPage(pageIndex);
    try {
      return page.search(needle);
    } finally {
      page.destroy();
    }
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

  public convertToBuffer(format: string, options?: string): Uint8Array {
    return this.requireRaw().convertToBuffer(format, options);
  }

  public bake(): void {
    this.requireRaw().bake();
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
// PDFObject, PDFGraftMap, PDFAnnotation, PDFWidget, PDFPage, PDFDocument, Story
// ---------------------------------------------------------------------------

export class PDFObject extends DisposableHandle<RawPDFObject> {
  private constructor(raw: RawPDFObject) {
    super(raw);
  }

  /** @internal */
  public static _fromRaw(raw: RawPDFObject): PDFObject { return new PDFObject(raw); }

  public getKind(): number { return this.requireRaw().getKind(); }
  public isIndirect(): boolean { return this.requireRaw().isIndirect(); }
  public asIndirect(): number { return this.requireRaw().asIndirect(); }
  public asGeneration(): number { return this.requireRaw().asGeneration(); }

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

  public asBoolean(): boolean { return this.requireRaw().asBoolean(); }
  public asInteger(): number { return this.requireRaw().asInteger(); }
  public asReal(): number { return this.requireRaw().asNumber(); }
  public asNumber(): number { return this.requireRaw().asNumber(); }
  public asName(): string { return this.requireRaw().asString(); }
  public asString(): string { return this.requireRaw().asString(); }
  public asByteString(): Uint8Array { return this.requireRaw().asByteString(); }

  public resolve(): PDFObject { return new PDFObject(this.requireRaw().resolve()); }
  public size(): number { return this.requireRaw().size(); }
  public get length(): number { return this.size(); }

  public has(key: string | number): boolean {
    if (typeof key === "number") {
      return key >= 0 && key < this.size();
    }
    return this.requireRaw().hasKey(key);
  }

  public getKeys(): string[] {
    return JSON.parse(this.requireRaw().getKeysJson()) as string[];
  }

  public get(key: string | number): PDFObject {
    return new PDFObject(typeof key === "number" ? this.requireRaw().getIndex(key) : this.requireRaw().get(key));
  }

  public put(key: string | number, value: PDFObject): void {
    if (typeof key === "number") {
      this.requireRaw().putIndex(key, value._raw());
    } else {
      this.requireRaw().put(key, value._raw());
    }
  }

  public push(value: PDFObject): void { this.requireRaw().push(value._raw()); }

  public insert(index: number, value: PDFObject): void {
    this.requireRaw().insertIndex(index, value._raw());
  }

  public delete(key: string | number): void {
    if (typeof key === "number") {
      this.requireRaw().deleteIndex(key);
    } else {
      this.requireRaw().deleteKey(key);
    }
  }

  public forEach(callback: (value: PDFObject, key: string | number) => void): void {
    if (this.isArray()) {
      const n = this.size();
      for (let i = 0; i < n; i++) {
        const item = this.get(i);
        callback(item, i);
      }
    } else if (this.isDictionary()) {
      for (const k of this.getKeys()) {
        const item = this.get(k);
        callback(item, k);
      }
    }
  }

  public readStream(raw = false): Uint8Array { return this.requireRaw().readStream(raw); }
  public readRawStream(): Uint8Array { return this.requireRaw().readStream(true); }
  public writeStream(data: Uint8Array | string): void {
    const bytes = typeof data === "string" ? new TextEncoder().encode(data) : data;
    this.requireRaw().writeStream(bytes, false);
  }
  public writeRawStream(data: Uint8Array): void {
    this.requireRaw().writeStream(data, true);
  }

  public print(tight = false): string { return this.requireRaw().print(tight); }
  public override toString(): string { return this.print(false); }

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

  public graftObject(dst: PDFDocument, obj: PDFObject): PDFObject {
    return PDFObject._fromRaw(this.requireRaw().graftObject(dst._raw(), obj._raw()));
  }
}

export class PDFAnnotation extends DisposableHandle<RawPDFAnnotation> {
  public static readonly IS_INVISIBLE = 1 << 0;
  public static readonly IS_HIDDEN = 1 << 1;
  public static readonly IS_PRINT = 1 << 2;
  public static readonly IS_NO_ZOOM = 1 << 3;
  public static readonly IS_NO_ROTATE = 1 << 4;
  public static readonly IS_NO_VIEW = 1 << 5;
  public static readonly IS_READ_ONLY = 1 << 6;
  public static readonly IS_LOCKED = 1 << 7;
  public static readonly IS_TOGGLE_NO_VIEW = 1 << 8;
  public static readonly IS_LOCKED_CONTENTS = 1 << 9;

  private hot = false;
  private active = false;

  protected constructor(raw: RawPDFAnnotation) {
    super(raw);
  }

  /** @internal */
  public static _fromRaw(raw: RawPDFAnnotation): PDFAnnotation { return new PDFAnnotation(raw); }

  private detail(): RawFullAnnotJson {
    return JSON.parse(this.requireRaw().detailJson()) as RawFullAnnotJson;
  }

  public getInfo(): AnnotationInfo {
    return parseAnnotInfo(JSON.parse(this.requireRaw().infoJson()) as RawAnnotJson);
  }

  public getObject(): PDFObject { return PDFObject._fromRaw(this.requireRaw().getObject()); }
  public getType(): string { return this.getInfo().subtype; }
  public getSubtype(): string { return this.getInfo().subtype; }

  // --- Flags (26 methods) ---
  public getFlags(): number { return this.getInfo().flags; }
  public setFlags(flags: number): void { this.requireRaw().setFlags(flags >>> 0); }
  public hasFlag(flag: number): boolean { return (this.getFlags() & flag) === flag; }
  public setFlag(flag: number): void { this.setFlags(this.getFlags() | flag); }
  public clearFlag(flag: number): void { this.setFlags(this.getFlags() & ~flag); }

  public isInvisible(): boolean { return this.hasFlag(PDFAnnotation.IS_INVISIBLE); }
  public setInvisible(v: boolean): void { v ? this.setFlag(PDFAnnotation.IS_INVISIBLE) : this.clearFlag(PDFAnnotation.IS_INVISIBLE); }
  public isHidden(): boolean { return this.hasFlag(PDFAnnotation.IS_HIDDEN); }
  public setHidden(v: boolean): void { v ? this.setFlag(PDFAnnotation.IS_HIDDEN) : this.clearFlag(PDFAnnotation.IS_HIDDEN); }
  public isPrinted(): boolean { return this.hasFlag(PDFAnnotation.IS_PRINT); }
  public setPrinted(v: boolean): void { v ? this.setFlag(PDFAnnotation.IS_PRINT) : this.clearFlag(PDFAnnotation.IS_PRINT); }
  public isNoZoom(): boolean { return this.hasFlag(PDFAnnotation.IS_NO_ZOOM); }
  public setNoZoom(v: boolean): void { v ? this.setFlag(PDFAnnotation.IS_NO_ZOOM) : this.clearFlag(PDFAnnotation.IS_NO_ZOOM); }
  public isNoRotate(): boolean { return this.hasFlag(PDFAnnotation.IS_NO_ROTATE); }
  public setNoRotate(v: boolean): void { v ? this.setFlag(PDFAnnotation.IS_NO_ROTATE) : this.clearFlag(PDFAnnotation.IS_NO_ROTATE); }
  public isNoView(): boolean { return this.hasFlag(PDFAnnotation.IS_NO_VIEW); }
  public setNoView(v: boolean): void { v ? this.setFlag(PDFAnnotation.IS_NO_VIEW) : this.clearFlag(PDFAnnotation.IS_NO_VIEW); }
  public isReadOnly(): boolean { return this.hasFlag(PDFAnnotation.IS_READ_ONLY); }
  public setReadOnly(v: boolean): void { v ? this.setFlag(PDFAnnotation.IS_READ_ONLY) : this.clearFlag(PDFAnnotation.IS_READ_ONLY); }
  public isLocked(): boolean { return this.hasFlag(PDFAnnotation.IS_LOCKED); }
  public setLocked(v: boolean): void { v ? this.setFlag(PDFAnnotation.IS_LOCKED) : this.clearFlag(PDFAnnotation.IS_LOCKED); }
  public isToggleNoView(): boolean { return this.hasFlag(PDFAnnotation.IS_TOGGLE_NO_VIEW); }
  public setToggleNoView(v: boolean): void { v ? this.setFlag(PDFAnnotation.IS_TOGGLE_NO_VIEW) : this.clearFlag(PDFAnnotation.IS_TOGGLE_NO_VIEW); }
  public isLockedContents(): boolean { return this.hasFlag(PDFAnnotation.IS_LOCKED_CONTENTS); }
  public setLockedContents(v: boolean): void { v ? this.setFlag(PDFAnnotation.IS_LOCKED_CONTENTS) : this.clearFlag(PDFAnnotation.IS_LOCKED_CONTENTS); }

  // --- Geometry & Bounds ---
  public getRect(): Rect { return this.getInfo().rect; }
  public setRect(rect: RectLike): void { this.requireRaw().setRect(Rect.from(rect).toFloat32Array()); }
  public getBounds(): Rect { return this.getRect(); }
  public setBounds(rect: RectLike): void { this.setRect(rect); }
  public getInnerRect(): Rect { return Rect.from(this.detail().inner_rect); }

  // --- Contents, Author, Metadata & Dates ---
  public getContents(): string { return this.getInfo().contents; }
  public setContents(contents: string): void { this.requireRaw().setContents(contents); }
  public getRichContents(): string | null { return this.detail().rich_contents; }
  public setRichContents(xhtml: string): void { this.requireRaw().setRichContents(xhtml); }
  public getAuthor(): string { return this.detail().author ?? ""; }
  public setAuthor(author: string): void { this.requireRaw().setAuthor(author); }
  public getSubject(): string { return this.detail().subject ?? ""; }
  public setSubject(subject: string): void { this.requireRaw().setSubject(subject); }
  public getName(): string { return this.detail().name ?? ""; }
  public setName(name: string): void { this.requireRaw().setName(name); }
  public getIntent(): string | null { return this.detail().intent; }
  public setIntent(intent: string | null): void { this.requireRaw().setIntent(intent ?? undefined); }
  public getLanguage(): string | null { return this.detail().language; }
  public setLanguage(lang: string): void { this.requireRaw().setLanguage(lang); }
  public getModificationDate(): string | null { return this.detail().modified; }
  public setModificationDate(pdfDate: string): void { this.requireRaw().setModificationDate(pdfDate); }
  public getCreationDate(): string | null { return this.detail().created; }
  public setCreationDate(pdfDate: string): void { this.requireRaw().setCreationDate(pdfDate); }

  // --- Colors, Opacity & Blend Mode ---
  public getColor(): number[] { return this.getInfo().color; }
  public setColor(color: readonly number[]): void { this.requireRaw().setColor(new Float32Array(color)); }
  public clearColor(): void { this.requireRaw().clearColor(); }
  public getInteriorColor(): number[] { return this.getInfo().interiorColor; }
  public setInteriorColor(color: readonly number[]): void { this.requireRaw().setInteriorColor(new Float32Array(color)); }
  public clearInteriorColor(): void { this.requireRaw().clearInteriorColor(); }
  public getOpacity(): number { return this.getInfo().opacity; }
  public setOpacity(opacity: number): void { this.requireRaw().setOpacity(opacity); }
  public getBlendMode(): string { return this.detail().blend_mode ?? "Normal"; }
  public setBlendMode(mode: string | null): void { this.requireRaw().setBlendMode(mode ?? undefined); }

  // --- Border & Dash Pattern ---
  public getBorder(): AnnotationBorder {
    const d = this.detail();
    return {
      width: d.border_width,
      style: d.border_style,
      dashPattern: d.border_dash,
      effect: d.border_effect,
      intensity: d.border_intensity,
    };
  }
  public setBorder(border: Partial<AnnotationBorder>): void {
    const cur = this.getBorder();
    const width = border.width ?? cur.width;
    const style = border.style ?? cur.style;
    const dashes = border.dashPattern ?? cur.dashPattern;
    const intensity =
      (border.effect ?? cur.effect) === "Cloudy" ? (border.intensity ?? (cur.intensity || 1)) : 0;
    this.requireRaw().setBorderFull(width, style, new Float32Array(dashes), intensity);
  }
  public getBorderWidth(): number { return this.detail().border_width; }
  public setBorderWidth(width: number): void { this.requireRaw().setBorderWidth(width); }
  public getBorderStyle(): string { return this.detail().border_style; }
  public setBorderStyle(style: string): void { this.setBorder({ style }); }
  public getBorderEffect(): string { return this.detail().border_effect; }
  public setBorderEffect(effect: "None" | "Cloudy" | string): void {
    this.setBorder({ effect, intensity: effect === "Cloudy" ? (this.getBorderEffectIntensity() || 1) : 0 });
  }
  public getBorderEffectIntensity(): number { return this.detail().border_intensity; }
  public setBorderEffectIntensity(intensity: number): void {
    this.setBorder({ effect: intensity > 0 ? "Cloudy" : "None", intensity });
  }
  public getLineDashPattern(): number[] { return this.detail().border_dash; }
  public setLineDashPattern(dashes: readonly number[]): void {
    this.setBorder({ style: dashes.length > 0 ? "Dashed" : "Solid", dashPattern: Array.from(dashes) });
  }
  public clearLineDashPattern(): void {
    this.setBorder({ style: "Solid", dashPattern: [] });
  }

  // --- Line, Endings, Leaders, Caption & Callout ---
  public getLine(): [Point, Point] | null {
    const l = this.detail().line;
    return l ? [new Point(l[0], l[1]), new Point(l[2], l[3])] : null;
  }
  public setLine(a: PointLike, b: PointLike): void {
    const pa = Point.from(a);
    const pb = Point.from(b);
    this.requireRaw().setLine(pa.x, pa.y, pb.x, pb.y);
  }
  public getLineEndingStyles(): [string, string] {
    const le = this.detail().line_endings;
    return [le[0], le[1]];
  }
  public setLineEndingStyles(startStyle: string, endStyle = "None"): void {
    this.requireRaw().setLineEndings(startStyle, endStyle);
  }
  public getLineLeaderLength(): number { return this.detail().leader; }
  public setLineLeaderLength(length: number): void {
    const d = this.detail();
    this.requireRaw().setLineDetails(
      length,
      d.leader_extension,
      d.leader_offset,
      d.has_caption ? d.caption_position : undefined,
      d.caption_offset[0],
      d.caption_offset[1],
    );
  }
  public getLineLeaderExtension(): number { return this.detail().leader_extension; }
  public setLineLeaderExtension(ext: number): void {
    const d = this.detail();
    this.requireRaw().setLineDetails(
      d.leader,
      ext,
      d.leader_offset,
      d.has_caption ? d.caption_position : undefined,
      d.caption_offset[0],
      d.caption_offset[1],
    );
  }
  public getLineLeaderOffset(): number { return this.detail().leader_offset; }
  public setLineLeaderOffset(offset: number): void {
    const d = this.detail();
    this.requireRaw().setLineDetails(
      d.leader,
      d.leader_extension,
      offset,
      d.has_caption ? d.caption_position : undefined,
      d.caption_offset[0],
      d.caption_offset[1],
    );
  }
  public hasLineCaption(): boolean { return this.detail().has_caption; }
  public setLineCaption(enabled: boolean): void {
    const d = this.detail();
    this.requireRaw().setLineDetails(
      d.leader,
      d.leader_extension,
      d.leader_offset,
      enabled ? d.caption_position : undefined,
      d.caption_offset[0],
      d.caption_offset[1],
    );
  }
  public getLineCaptionPosition(): string { return this.detail().caption_position; }
  public setLineCaptionPosition(position: "Inline" | "Top" | string): void {
    const d = this.detail();
    this.requireRaw().setLineDetails(
      d.leader,
      d.leader_extension,
      d.leader_offset,
      position,
      d.caption_offset[0],
      d.caption_offset[1],
    );
  }
  public getLineCaptionOffset(): Point {
    const off = this.detail().caption_offset;
    return new Point(off[0], off[1]);
  }
  public setLineCaptionOffset(offset: PointLike): void {
    const d = this.detail();
    const p = Point.from(offset);
    this.requireRaw().setLineDetails(
      d.leader,
      d.leader_extension,
      d.leader_offset,
      d.has_caption ? d.caption_position : "Inline",
      p.x,
      p.y,
    );
  }
  public getCallout(): Point[] {
    return this.detail().callout.map((p) => new Point(p[0], p[1]));
  }
  public setCallout(points: readonly PointLike[]): void {
    const flat = new Float32Array(points.length * 2);
    points.forEach((pt, idx) => {
      const p = Point.from(pt);
      flat[idx * 2] = p.x;
      flat[idx * 2 + 1] = p.y;
    });
    this.requireRaw().setCallout(flat);
  }

  // --- Vertices, QuadPoints & InkList ---
  public getVertexCount(): number { return this.detail().vertices.length; }
  public getVertices(): Point[] { return this.detail().vertices.map((p) => new Point(p[0], p[1])); }
  public getVertex(index: number): Point {
    const v = this.detail().vertices[index];
    if (!v) throw new RangeError(`Vertex index ${index} out of range`);
    return new Point(v[0], v[1]);
  }
  public setVertices(points: readonly PointLike[]): void {
    const flat = new Float32Array(points.length * 2);
    points.forEach((pt, idx) => {
      const p = Point.from(pt);
      flat[idx * 2] = p.x;
      flat[idx * 2 + 1] = p.y;
    });
    this.requireRaw().setVertices(flat);
  }
  public setVertex(index: number, point: PointLike): void {
    const verts = this.getVertices();
    if (index < 0 || index >= verts.length) throw new RangeError(`Vertex index ${index} out of range`);
    verts[index] = Point.from(point);
    this.setVertices(verts);
  }
  public addVertex(point: PointLike): void {
    const verts = this.getVertices();
    verts.push(Point.from(point));
    this.setVertices(verts);
  }
  public clearVertices(): void { this.setVertices([]); }

  public getQuadPointCount(): number { return this.detail().quads.length; }
  public getQuadPoints(): Quad[] { return this.detail().quads.map((q) => Quad.fromArray(q)); }
  public setQuadPoints(quads: readonly QuadLike[]): void {
    const flat = new Float32Array(quads.length * 8);
    quads.forEach((ql, idx) => {
      const q = Quad.from(ql).toTuple();
      flat.set(q, idx * 8);
    });
    this.requireRaw().setQuadPoints(flat);
  }
  public addQuadPoint(quad: QuadLike): void {
    const list = this.getQuadPoints();
    list.push(Quad.from(quad));
    this.setQuadPoints(list);
  }
  public clearQuadPoints(): void { this.setQuadPoints([]); }

  public getInkListCount(): number { return this.detail().ink_list.length; }
  public getInkList(): Point[][] {
    return this.detail().ink_list.map((stroke) => stroke.map((p) => new Point(p[0], p[1])));
  }
  public setInkList(strokes: readonly (readonly PointLike[])[]): void {
    const payload = strokes.map((s) => s.map((pt) => Point.from(pt).toTuple()));
    this.requireRaw().setInkListJson(JSON.stringify(payload));
  }
  public addInkListStroke(stroke: readonly PointLike[]): void {
    const list = this.getInkList();
    list.push(stroke.map((pt) => Point.from(pt)));
    this.setInkList(list);
  }
  public clearInkList(): void { this.setInkList([]); }

  // --- Icon, Open, Popup, Quadding & Default Appearance ---
  public getIcon(): string { return this.detail().icon ?? ""; }
  public setIcon(icon: string): void { this.requireRaw().setIcon(icon); }
  public get isOpen(): boolean { return super.isOpen; }
  public getOpen(): boolean { return this.detail().is_open; }
  public isPopupOpen(): boolean { return this.detail().is_open; }
  public setOpen(open: boolean): void { this.requireRaw().setOpen(open); }
  public hasPopup(): boolean { return this.detail().has_popup; }
  public getPopup(): PDFAnnotation | null {
    const p = this.requireRaw().getPopup();
    return p ? PDFAnnotation._fromRaw(p) : null;
  }
  public setPopup(rect: RectLike, isOpen = true): PDFAnnotation {
    return PDFAnnotation._fromRaw(this.requireRaw().setPopup(Rect.from(rect).toFloat32Array(), isOpen));
  }
  public getQuadding(): number { return this.detail().quadding; }
  public setQuadding(quadding: number): void { this.requireRaw().setQuadding(quadding); }
  public getDefaultAppearance(): DefaultAppearanceInfo {
    const d = this.detail();
    return { font: d.da_font, size: d.da_size, color: d.da_color };
  }
  public setDefaultAppearance(font: string, size: number, color: readonly number[] = [0]): void {
    this.requireRaw().setDefaultAppearance(font, size, new Float32Array(color));
  }
  public getDefaultStyle(): string | null { return this.detail().default_style; }
  public setDefaultStyle(css: string): void { this.requireRaw().setDefaultStyle(css); }

  // --- Link, Filespec, Overlay, Stamp & Rotation ---
  public getLink(): Link | null {
    const raw = this.requireRaw().getLink();
    return raw ? Link._fromRaw(raw) : null;
  }
  public setLinkURI(uri: string): void { this.requireRaw().setLinkURI(uri); }
  public setLinkPage(page: number, x = 0, y = 0, zoom = 0): void {
    this.requireRaw().setLinkPage(page, x, y, zoom);
  }
  public hasFilespec(): boolean { return this.detail().has_filespec; }
  public getFilespec(): AnnotationFilespecInfo | null {
    const d = this.detail();
    if (!d.has_filespec || !d.filespec_name) return null;
    return {
      filename: d.filespec_name,
      mimeType: d.filespec_mime,
      description: d.filespec_description,
    };
  }
  public setFilespec(
    filename: string,
    data: Uint8Array,
    opts?: { mimeType?: string; description?: string },
  ): void {
    this.requireRaw().setFilespec(filename, data, opts?.mimeType, opts?.description);
  }
  public extractFilespec(): Uint8Array { return this.requireRaw().extractFilespec(); }

  public getOverlayText(): string { return this.detail().overlay_text ?? ""; }
  public setOverlayText(text: string, repeat = this.getOverlayRepeat()): void {
    this.requireRaw().setOverlay(text || undefined, repeat);
  }
  public getOverlayRepeat(): boolean { return this.detail().overlay_repeat; }
  public setOverlayRepeat(repeat: boolean): void {
    this.requireRaw().setOverlay(this.getOverlayText() || undefined, repeat);
  }
  public setStampImage(imageBytes: Uint8Array): void {
    this.requireRaw().setStampImage(imageBytes);
  }
  public getRotation(): number { return this.detail().rotation; }
  public setRotation(degrees: number): void { this.requireRaw().setRotation(degrees); }

  // --- Appearance, Transform, Events & Hotspot State ---
  public hasAppearance(): boolean { return this.detail().has_appearance; }
  public getAppearanceState(): string | null { return this.detail().appearance_state; }
  public setAppearanceState(stateName: string | null): void {
    this.requireRaw().setAppearanceState(stateName ?? undefined);
  }
  public getAppearance(kind: "N" | "R" | "D" = "N", stateName?: string): PDFObject {
    return PDFObject._fromRaw(this.requireRaw().getAppearance(kind, stateName));
  }
  public setAppearance(formXObject: PDFObject): void {
    this.requireRaw().setAppearance(formXObject._raw());
  }
  public clearAppearance(): void { this.requireRaw().clearAppearance(); }
  public transform(matrix: MatrixLike): void {
    this.requireRaw().transform(Matrix.from(matrix).toFloat32Array());
  }
  public getEvent(trigger: string): string | null {
    return this.requireRaw().getEventScript(trigger) ?? null;
  }
  public setEvent(trigger: string, script: string | null): void {
    this.requireRaw().setEventScript(trigger, script ?? undefined);
  }
  public hasHotspot(): boolean {
    const t = this.getType();
    return t === "Widget" || t === "Link" || t === "Text" || t === "FileAttachment";
  }
  public isHot(): boolean { return this.hot; }
  public isActive(): boolean { return this.active; }
  public isUp(): boolean { return !this.active; }
  public setHotspotState(state: { hot?: boolean; active?: boolean }): void {
    if (state.hot !== undefined) this.hot = state.hot;
    if (state.active !== undefined) this.active = state.active;
  }

  // --- Redaction, Appearance Update, Rendering, Widget Cast & Replies/Reviews ---
  public applyRedaction(blackBoxes = true): void { this.requireRaw().applyRedaction(blackBoxes); }
  public update(): boolean { return this.requireRaw().update(); }
  public toDisplayList(): DisplayList { return DisplayList._fromRaw(this.requireRaw().toDisplayList()); }
  public toPixmap(
    matrix: MatrixLike = Matrix.identity(),
    colorSpace?: ColorSpace,
    alpha = true,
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
  public run(device: Device, matrix: MatrixLike = Matrix.identity()): void {
    this.requireRaw().run(device._raw(), Matrix.from(matrix).toFloat32Array());
  }
  public isWidget(): boolean { return this.requireRaw().isWidget(); }
  public asWidget(): PDFWidget { return PDFWidget._fromRaw(this.requireRaw().asWidget()); }

  public addReply(contents: string, author?: string): PDFAnnotation {
    return PDFAnnotation._fromRaw(this.requireRaw().addReply(contents, author));
  }
  public getReplyIndices(): number[] {
    return JSON.parse(this.requireRaw().getReplyIndicesJson()) as number[];
  }
  public addReview(author: string, state: string): void {
    this.requireRaw().addReview(author, state);
  }
  public getReviews(model: "Review" | "Marked" = "Review"): AnnotationReviewInfo[] {
    return JSON.parse(this.requireRaw().getReviewsJson(model)) as AnnotationReviewInfo[];
  }

  /** @internal */
  public _raw(): RawPDFAnnotation { return this.requireRaw(); }
}

export class PDFWidget extends DisposableHandle<RawPDFWidget> {
  private editing = false;

  private constructor(raw: RawPDFWidget) {
    super(raw);
  }

  /** @internal */
  public static _fromRaw(raw: RawPDFWidget): PDFWidget { return new PDFWidget(raw); }

  private detail(): RawWidgetDetailJson {
    return JSON.parse(this.requireRaw().widgetDetailJson()) as RawWidgetDetailJson;
  }

  public getInfo(): AnnotationInfo {
    return parseAnnotInfo(JSON.parse(this.requireRaw().infoJson()) as RawAnnotJson);
  }

  public asAnnotation(): PDFAnnotation {
    return PDFAnnotation._fromRaw(this.requireRaw().asAnnotation());
  }

  public getObject(): PDFObject {
    return PDFObject._fromRaw(this.requireRaw().getObject());
  }

  public getName(): string { return this.detail().field_name; }
  public getFieldName(): string | null { return this.getInfo().fieldName; }
  public getFieldType(): string | null { return this.detail().field_type; }
  public getFieldFlags(): number { return this.detail().field_flags; }
  public setFieldFlags(flags: number): void { this.requireRaw().setFieldFlags(flags >>> 0); }
  public getLabel(): string { return this.detail().label ?? ""; }
  public setLabel(label: string): void { this.requireRaw().setLabel(label); }
  public getValue(): string { return this.detail().value; }
  public getChoices(): string[] { return this.detail().choices; }
  public getDefaultValue(): string { return this.detail().default_value; }

  public setValue(value: string): void { this.requireRaw().setValue(value); }
  public setTextValue(value: string): void { this.requireRaw().setTextValue(value); }
  public setChoiceValue(value: string | readonly string[]): void {
    const payload = typeof value === "string" ? JSON.stringify([value]) : JSON.stringify(value);
    this.requireRaw().setChoiceValueJson(payload);
  }
  public toggle(): boolean { return this.requireRaw().toggle(); }

  public isChecked(): boolean { return this.detail().is_checked; }
  public isReadOnly(): boolean { return this.detail().is_read_only; }
  public setReadOnly(readOnly: boolean): void { this.requireRaw().setReadOnly(readOnly); }
  public isRequired(): boolean { return this.detail().is_required; }
  public isComb(): boolean { return this.detail().is_comb; }
  public isMultiline(): boolean { return this.detail().is_multiline; }
  public isPassword(): boolean { return this.detail().is_password; }
  public getMaxLen(): number | null { return this.detail().max_len; }
  public setMaxLen(maxLen: number | null): void { this.requireRaw().setMaxLen(maxLen ?? 0); }

  public getOptions(): WidgetOption[] { return this.detail().options; }
  public setOptions(options: ReadonlyArray<string | WidgetOption>): void {
    this.requireRaw().setOptionsJson(JSON.stringify(options));
  }

  public isSigned(): boolean { return this.detail().is_signed; }
  public sign(
    pkcs12: Uint8Array,
    password: string,
    opts?: { reason?: string; location?: string },
  ): void {
    this.requireRaw().signPkcs12(pkcs12, password, opts?.reason, opts?.location);
  }
  public clearSignature(): void { this.requireRaw().clearSignature(); }

  public verify(): WidgetSignatureCheck {
    const r = JSON.parse(this.requireRaw().verifyJson()) as {
      is_signed: boolean;
      is_valid: boolean;
      digest_matches: boolean;
      signature_valid: boolean;
      certificate_trusted: boolean;
      has_later_changes: boolean;
      signer_name: string | null;
      reason: string | null;
      location: string | null;
    };
    return {
      isSigned: r.is_signed,
      isValid: r.is_valid,
      digestMatches: r.digest_matches,
      signatureValid: r.signature_valid,
      certificateTrusted: r.certificate_trusted,
      hasLaterChanges: r.has_later_changes,
      signerName: r.signer_name,
      reason: r.reason,
      location: r.location,
    };
  }

  public checkDigest(): boolean { return this.verify().digestMatches; }
  public checkCertificate(): boolean { return this.verify().certificateTrusted; }
  public incrementalChangeSinceSigning(): boolean { return this.verify().hasLaterChanges; }

  public layoutTextWidget(): TextWidgetLayout {
    const raw = JSON.parse(this.requireRaw().layoutTextWidgetJson()) as {
      rect: [number, number, number, number];
      lines: Array<{
        index: number;
        text: string;
        rect: [number, number, number, number];
        chars: Array<{ ch: string; index: number; rect: [number, number, number, number] }>;
      }>;
    };
    return {
      rect: Rect.from(raw.rect),
      lines: raw.lines.map((l) => ({
        index: l.index,
        text: l.text,
        rect: Rect.from(l.rect),
        chars: l.chars.map((c) => ({ ch: c.ch, index: c.index, rect: Rect.from(c.rect) })),
      })),
    };
  }

  public getEditingState(): boolean { return this.editing; }
  public setEditingState(editing: boolean): void { this.editing = editing; }
  public update(): boolean { return this.requireRaw().update(); }
}

export class PDFPage extends DisposableHandle<RawPDFPage> {
  private constructor(raw: RawPDFPage) {
    super(raw);
  }

  /** @internal */
  public static _fromRaw(raw: RawPDFPage): PDFPage { return new PDFPage(raw); }

  public asPage(): Page { return Page._fromRaw(this.requireRaw().asPage()); }
  public getObject(): PDFObject { return PDFObject._fromRaw(this.requireRaw().getObject()); }
  public getBounds(): Rect { return Rect.from(this.requireRaw().getBounds()); }
  public getPageBox(boxName: PageBoxName = "CropBox"): Rect {
    return Rect.from(this.requireRaw().getPageBox(boxName));
  }
  public setPageBox(boxName: PageBoxName, rect: RectLike): void {
    this.requireRaw().setPageBox(boxName, Rect.from(rect).toFloat32Array());
  }
  public getRotation(): number { return this.requireRaw().getRotation(); }
  public setRotation(degrees: number): void { this.requireRaw().setRotation(degrees); }
  public getTransform(): Matrix { return Matrix.from(this.requireRaw().getTransform()); }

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

  public toDisplayList(showExtras = true): DisplayList {
    return DisplayList._fromRaw(this.requireRaw().toDisplayList(showExtras));
  }

  public toStructuredText(options?: string): StructuredText {
    return StructuredText._fromRaw(this.requireRaw().toStructuredText(options));
  }

  public run(device: Device, matrix: MatrixLike = Matrix.identity(), showExtras = true): void {
    this.requireRaw().run(device._raw(), Matrix.from(matrix).toFloat32Array(), showExtras);
  }

  public countAnnotations(): number { return this.requireRaw().countAnnotations(); }
  public getAnnotation(index: number): PDFAnnotation {
    return PDFAnnotation._fromRaw(this.requireRaw().getAnnotation(index));
  }

  public getAnnotations(): PDFAnnotation[] {
    const count = this.countAnnotations();
    const out: PDFAnnotation[] = [];
    for (let i = 0; i < count; i++) {
      out.push(this.getAnnotation(i));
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

  public createWidget(name: string, fieldType: string, rect: RectLike = [72, 72, 220, 100]): PDFWidget {
    return PDFWidget._fromRaw(
      this.requireRaw().createWidget(name, fieldType, Rect.from(rect).toFloat32Array()),
    );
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

  public getLinks(): Link[] {
    const count = this.requireRaw().countLinks();
    const out: Link[] = [];
    for (let i = 0; i < count; i++) {
      out.push(Link._fromRaw(this.requireRaw().getLink(i)));
    }
    return out;
  }

  public createLink(bounds: RectLike, uri: string): Link {
    return Link._fromRaw(this.requireRaw().createLink(Rect.from(bounds).toFloat32Array(), uri));
  }

  public deleteLink(link: Link): void {
    this.requireRaw().deleteLink(link._raw());
    link.destroy();
  }

  public applyRedactions(blackBoxes = true): void {
    this.requireRaw().applyRedactions(blackBoxes);
  }

  public redact(rects: readonly RectLike[], overlayText?: string): void {
    const flat = flattenRects(rects);
    this.requireRaw().redactRects(flat, overlayText);
  }

  public addOcrLayer(words: readonly OcrWordInput[], language?: string): void {
    this.requireRaw().addOcrLayerJson(serializeOcrPayload(words, language));
  }

  public update(): boolean { return this.requireRaw().update(); }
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

  public static openDocument(bytes: Uint8Array): PDFDocument {
    return new PDFDocument(bytes);
  }

  public asDocument(): Document { return Document._fromRaw(this.requireRaw().asDocument()); }
  public isPDF(): boolean { return this.requireRaw().isPDF(); }

  // --- Pages ---
  public countPages(): number { return this.requireRaw().countPages(); }
  public loadPage(index: number): PDFPage { return PDFPage._fromRaw(this.requireRaw().loadPage(index)); }
  public findPage(pageObjOrNum: PDFObject | number): number {
    const num = typeof pageObjOrNum === "number" ? pageObjOrNum : pageObjOrNum.asIndirect();
    return this.requireRaw().findPage(num);
  }
  public insertPage(at: number, width = 595, height = 842, rotate = 0): PDFObject {
    return PDFObject._fromRaw(this.requireRaw().insertPage(at, width, height, rotate));
  }
  public addPage(
    mediabox: RectLike = [0, 0, 595, 842],
    rotate = 0,
    resources?: PDFObject,
    contents?: Uint8Array | string,
  ): PDFObject {
    const streamBytes =
      typeof contents === "string" ? new TextEncoder().encode(contents) : contents;
    return PDFObject._fromRaw(
      this.requireRaw().addPage(Rect.from(mediabox).toFloat32Array(), rotate, resources?._raw(), streamBytes),
    );
  }
  public deletePage(at: number): void { this.requireRaw().deletePage(at); }
  public movePage(fromIndex: number, toIndex: number): void {
    this.requireRaw().movePage(fromIndex, toIndex);
  }
  public rearrangePages(order: readonly number[]): void {
    this.requireRaw().rearrangePages(new Uint32Array(order));
  }

  // --- Objects, Streams, Images & Fonts ---
  public countObjects(): number { return this.requireRaw().countObjects(); }
  public createObject(): PDFObject { return PDFObject._fromRaw(this.requireRaw().createObject()); }
  public deleteObject(objOrNum: PDFObject | number): void {
    const num = typeof objOrNum === "number" ? objOrNum : objOrNum.asIndirect();
    this.requireRaw().deleteObject(num);
  }
  public getObject(objNum: number, generation = 0): PDFObject {
    return PDFObject._fromRaw(this.requireRaw().getObject(objNum, generation));
  }
  public getTrailer(): PDFObject { return PDFObject._fromRaw(this.requireRaw().getTrailer()); }
  public getRoot(): PDFObject { return PDFObject._fromRaw(this.requireRaw().getRoot()); }
  public getInfo(): PDFObject { return PDFObject._fromRaw(this.requireRaw().getInfo()); }
  public getVersion(): string { return this.requireRaw().getVersion(); }
  public setVersion(version: string): void { this.requireRaw().setVersion(version); }
  public getMetaData(key: string): string | null {
    const doc = this.asDocument();
    try {
      return doc.getMetaData(key);
    } finally {
      doc.destroy();
    }
  }
  public setMetaData(key: string, value?: string | null): void {
    const doc = this.asDocument();
    try {
      doc.setMetaData(key, value);
    } finally {
      doc.destroy();
    }
  }

  public newNull(): PDFObject { return PDFObject._fromRaw(this.requireRaw().newNull()); }
  public newBoolean(v: boolean): PDFObject { return PDFObject._fromRaw(this.requireRaw().newBoolean(v)); }
  public newInteger(v: number): PDFObject { return PDFObject._fromRaw(this.requireRaw().newInteger(v)); }
  public newReal(v: number): PDFObject { return PDFObject._fromRaw(this.requireRaw().newReal(v)); }
  public newString(v: string): PDFObject { return PDFObject._fromRaw(this.requireRaw().newString(v)); }
  public newByteString(bytes: Uint8Array): PDFObject { return PDFObject._fromRaw(this.requireRaw().newByteString(bytes)); }
  public newName(v: string): PDFObject { return PDFObject._fromRaw(this.requireRaw().newName(v)); }
  public newArray(): PDFObject { return PDFObject._fromRaw(this.requireRaw().newArray()); }
  public newDictionary(): PDFObject { return PDFObject._fromRaw(this.requireRaw().newDictionary()); }
  public newIndirect(objNum: number, generation = 0): PDFObject {
    return PDFObject._fromRaw(this.requireRaw().newIndirect(objNum, generation));
  }

  public addObject(obj: PDFObject): PDFObject { return PDFObject._fromRaw(this.requireRaw().addObject(obj._raw())); }
  public addStream(data: Uint8Array | string, dict?: PDFObject): PDFObject {
    const bytes = typeof data === "string" ? new TextEncoder().encode(data) : data;
    const d = dict ?? this.newDictionary();
    try {
      return PDFObject._fromRaw(this.requireRaw().addStream(bytes, d._raw()));
    } finally {
      if (!dict) d.destroy();
    }
  }
  public addRawStream(rawData: Uint8Array, dict?: PDFObject): PDFObject {
    const d = dict ?? this.newDictionary();
    try {
      return PDFObject._fromRaw(this.requireRaw().addRawStream(rawData, d._raw()));
    } finally {
      if (!dict) d.destroy();
    }
  }
  public addImage(image: Image): PDFObject {
    return PDFObject._fromRaw(this.requireRaw().addImage(image._raw()));
  }
  public addSimpleFont(font: Font, encoding?: "WinAnsi" | "MacRoman" | "MacExpert" | "Standard" | string): PDFObject {
    return PDFObject._fromRaw(this.requireRaw().addSimpleFont(font._raw(), encoding));
  }
  public addFont(font: Font): PDFObject {
    return PDFObject._fromRaw(this.requireRaw().addFont(font._raw()));
  }
  public addCJKFont(font: Font, ordering = "Identity", wmode: 0 | 1 = 0): PDFObject {
    return PDFObject._fromRaw(this.requireRaw().addCJKFont(font._raw(), ordering, wmode));
  }

  // --- Grafting & Merging ---
  public newGraftMap(): PDFGraftMap { return PDFGraftMap._fromRaw(this.requireRaw().newGraftMap()); }
  public graftObject(obj: PDFObject): PDFObject {
    return PDFObject._fromRaw(this.requireRaw().graftObject(obj._raw()));
  }
  public graftPage(dstAt: number, src: PDFDocument, srcPage: number): void {
    this.requireRaw().graftPage(dstAt, src._raw(), srcPage);
  }
  public mergePages(src: PDFDocument, pages: readonly number[] = [], dstAt = -1): void {
    this.requireRaw().mergePages(src._raw(), new Uint32Array(pages), dstAt);
  }
  public mergeFrom(src: PDFDocument, dstAt = -1): void {
    this.mergePages(src, [], dstAt);
  }

  // --- Security, State & Serialization ---
  public hasPermission(permission: string): boolean { return this.requireRaw().hasPermission(permission); }
  public needsPassword(): boolean { return this.requireRaw().needsPassword(); }
  public authenticatePassword(password: string): boolean { return this.requireRaw().authenticatePassword(password); }
  public isEncrypted(): boolean { return this.requireRaw().isEncrypted(); }
  public wasRepaired(): boolean { return this.requireRaw().wasRepaired(); }
  public hasUnsavedChanges(): boolean { return this.requireRaw().hasUnsavedChanges(); }
  public canBeSavedIncrementally(): boolean { return this.requireRaw().canBeSavedIncrementally(); }
  public saveToBuffer(options = ""): Uint8Array { return this.requireRaw().saveToBuffer(options); }
  public save(options = ""): Uint8Array { return this.requireRaw().save(options); }

  // --- Undo / Redo Journal ---
  public enableJournal(): void { this.requireRaw().enableJournal(); }
  public beginOperation(name: string): void { this.requireRaw().beginOperation(name); }
  public endOperation(): void { this.requireRaw().endOperation(); }
  public canUndo(): boolean { return this.requireRaw().canUndo(); }
  public canRedo(): boolean { return this.requireRaw().canRedo(); }
  public undoName(): string | null { return this.requireRaw().undoName() ?? null; }
  public redoName(): string | null { return this.requireRaw().redoName() ?? null; }
  public undo(): boolean { return this.requireRaw().undo(); }
  public redo(): boolean { return this.requireRaw().redo(); }

  // --- AcroForm, XFA & Widgets ---
  public hasAcroForm(): boolean { return this.requireRaw().hasAcroForm(); }
  public hasXFA(): boolean { return this.requireRaw().hasXFA(); }
  public createWidget(pageIndex: number, name: string, fieldType: string, rect: RectLike): PDFWidget {
    return PDFWidget._fromRaw(
      this.requireRaw().createWidget(pageIndex, name, fieldType, Rect.from(rect).toFloat32Array()),
    );
  }
  public findWidget(name: string): PDFWidget | null {
    const w = this.requireRaw().findWidget(name);
    return w ? PDFWidget._fromRaw(w) : null;
  }
  public getWidgets(): PDFWidget[] {
    const total = this.countPages();
    const out: PDFWidget[] = [];
    for (let i = 0; i < total; i++) {
      const p = this.loadPage(i);
      try {
        out.push(...p.getWidgets());
      } finally {
        p.destroy();
      }
    }
    return out;
  }
  public calculate(): void { this.requireRaw().calculate(); }

  // --- Protection, Optimization, Baking & Redaction ---
  public bake(bakeAnnots = true, bakeWidgets = true, cookie?: Cookie): void {
    if (cookie) {
      this.requireRaw().bakeWithCookie(bakeAnnots, bakeWidgets, cookie._raw());
    } else {
      this.requireRaw().bake(bakeAnnots, bakeWidgets);
    }
  }
  public applyRedactions(blackBoxes = true): void { this.requireRaw().applyRedactions(blackBoxes); }
  public redact(pageIndex: number, rects: readonly RectLike[], overlayText?: string): void {
    this.requireRaw().redactRects(pageIndex, flattenRects(rects), overlayText);
  }
  public sanitize(): void { this.requireRaw().processContents(0); }
  public outlineText(): void { this.requireRaw().processContents(1); }
  public recolor(target: "gray" | "rgb" | "cmyk"): void {
    this.requireRaw().recolorAll(target);
  }
  public rewriteImages(opts?: { targetDpi?: number; jpegQuality?: number }): void {
    this.requireRaw().rewriteImages(opts?.targetDpi ?? 0, opts?.jpegQuality ?? 80);
  }
  public subsetFonts(): void { this.requireRaw().subsetFonts(); }
  public deduplicate(): void { this.requireRaw().deduplicate(); }
  public trim(boxName?: PageBoxName): void { this.requireRaw().trim(boxName); }
  public poster(cols: number, rows: number): void { this.requireRaw().poster(cols, rows); }
  public audit(topN = 10): AuditReport {
    const raw = JSON.parse(this.requireRaw().auditJson(topN)) as {
      file_bytes: number;
      total_objects: number;
      reachable_objects: number;
      unused_objects: number;
      unused_bytes: number;
      categories: Array<{ category: string; object_count: number; total_bytes: number }>;
    };
    return {
      fileBytes: raw.file_bytes,
      totalObjects: raw.total_objects,
      reachableObjects: raw.reachable_objects,
      unusedObjects: raw.unused_objects,
      unusedBytes: raw.unused_bytes,
      categories: raw.categories.map((c) => ({
        category: c.category,
        objectCount: c.object_count,
        totalBytes: c.total_bytes,
      })),
    };
  }

  // --- XFDF & FDF Interchange ---
  public exportXfdf(): string { return this.requireRaw().exportXfdf(); }
  public exportXFDF(): string { return this.requireRaw().exportXfdf(); }
  public importXfdf(xml: string): void { this.requireRaw().importXfdf(xml); }
  public importXFDF(xml: string): void { this.requireRaw().importXfdf(xml); }
  public exportFDF(): Uint8Array { return this.requireRaw().exportFdf(); }
  public importFDF(data: Uint8Array): void { this.requireRaw().importFdf(data); }

  // --- Embedded Files & Portfolios ---
  public countEmbeddedFiles(): number { return this.requireRaw().countEmbeddedFiles(); }
  public getEmbeddedFiles(): EmbeddedFileInfo[] {
    const raw = JSON.parse(this.requireRaw().getEmbeddedFilesJson()) as Array<{
      name: string;
      filename: string;
      mime_type: string | null;
      description: string | null;
      size: number;
    }>;
    return raw.map((f) => ({
      name: f.name,
      filename: f.filename,
      mimeType: f.mime_type,
      description: f.description,
      size: f.size,
    }));
  }
  public extractEmbeddedFile(name: string): Uint8Array {
    return this.requireRaw().extractEmbeddedFile(name);
  }
  public addEmbeddedFile(
    filename: string,
    data: Uint8Array,
    opts?: { description?: string; mimeType?: string; relationship?: string },
  ): void {
    this.requireRaw().attachFile(filename, opts?.description, opts?.mimeType, opts?.relationship, data);
  }
  public attachFile(
    filename: string,
    data: Uint8Array,
    opts?: { description?: string; mimeType?: string; relationship?: string },
  ): void {
    this.addEmbeddedFile(filename, data, opts);
  }
  public deleteEmbeddedFile(name: string): boolean {
    return this.requireRaw().deleteEmbeddedFile(name);
  }
  public setCollection(viewMode: "details" | "tile" | "hidden" | "custom" | "none" = "details", initialDoc?: string): void {
    this.requireRaw().setCollection(viewMode, initialDoc);
  }
  public removeCollection(): void {
    this.requireRaw().setCollection("none", undefined);
  }

  // --- ZUGFeRD / Factur-X Invoices, OCR Layers & Outlines ---
  public extractInvoice(): InvoiceInfo | null {
    const json = this.requireRaw().extractInvoiceJson();
    if (!json) return null;
    const raw = JSON.parse(json) as {
      standard: string;
      profile: string;
      filename: string;
      invoice_number: string | null;
      issue_date: string | null;
      seller_name: string | null;
      buyer_name: string | null;
      currency: string | null;
      grand_total: string | null;
      due_payable: string | null;
      checksum_matches: boolean | null;
      xml: string;
    };
    return {
      standard: raw.standard,
      profile: raw.profile,
      filename: raw.filename,
      invoiceNumber: raw.invoice_number,
      issueDate: raw.issue_date,
      sellerName: raw.seller_name,
      buyerName: raw.buyer_name,
      currency: raw.currency,
      grandTotal: raw.grand_total,
      duePayable: raw.due_payable,
      checksumMatches: raw.checksum_matches,
      xml: raw.xml,
    };
  }

  public embedInvoice(
    xml: Uint8Array | string,
    opts?: { standard?: string; profile?: string },
  ): void {
    const bytes = typeof xml === "string" ? new TextEncoder().encode(xml) : xml;
    this.requireRaw().embedInvoice(bytes, opts?.standard, opts?.profile);
  }

  public addOcrLayer(pageIndex: number, words: readonly OcrWordInput[], language?: string): void {
    this.requireRaw().addOcrLayerJson(pageIndex, serializeOcrPayload(words, language));
  }

  public setOutline(items: readonly OutlineInput[]): void {
    this.requireRaw().setOutlineJson(JSON.stringify(items));
  }

  // --- Optional-Content Layers ---
  public countLayers(): number { return this.requireRaw().countLayers(); }
  public getLayers(): LayerInfo[] {
    return JSON.parse(this.requireRaw().getLayersJson()) as LayerInfo[];
  }
  public isLayerVisible(index: number): boolean { return this.requireRaw().isLayerVisible(index); }
  public setLayerVisible(index: number, visible: boolean): void {
    this.requireRaw().setLayerVisible(index, visible);
  }

  // --- Digital Signatures & Conformance Validation ---
  public signPkcs12(
    pkcs12: Uint8Array,
    password: string,
    opts?: { fieldName?: string; reason?: string; location?: string },
  ): void {
    this.requireRaw().signPkcs12(pkcs12, password, opts?.fieldName, opts?.reason, opts?.location);
  }

  public verifySignatures(): SignatureReport[] {
    const raw = JSON.parse(this.requireRaw().verifySignaturesJson()) as Array<{
      field_name: string;
      subfilter: string;
      signer_name: string | null;
      reason: string | null;
      location: string | null;
      digest_matches: boolean;
      signature_valid: boolean;
      is_valid: boolean;
      has_later_changes: boolean;
    }>;
    return raw.map((r) => ({
      fieldName: r.field_name,
      subfilter: r.subfilter,
      signerName: r.signer_name,
      reason: r.reason,
      location: r.location,
      digestMatches: r.digest_matches,
      signatureValid: r.signature_valid,
      isValid: r.is_valid,
      hasLaterChanges: r.has_later_changes,
    }));
  }

  public clearSignatures(fieldName?: string): void {
    this.requireRaw().clearSignatures(fieldName);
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
  public isFinished(): boolean { return this.requireRaw().isFinished(); }
  public reset(): void { this.requireRaw().reset(); }

  public appendBodyElement(tag: string, text?: string, styleProp?: string, styleVal?: string): void {
    this.requireRaw().appendBodyElement(tag, text, styleProp, styleVal);
  }
}

// ---------------------------------------------------------------------------
// Barcode & OcrEngine
// ---------------------------------------------------------------------------

export class Barcode {
  private static readonly FORMATS: readonly string[] = [
    "qr",
    "microqr",
    "rmqr",
    "aztec",
    "datamatrix",
    "pdf417",
    "micropdf417",
    "maxicode",
    "code128",
    "code39",
    "code93",
    "codabar",
    "itf",
    "ean13",
    "ean8",
    "upca",
    "upce",
    "gs1databar",
    "gs1databar_expanded",
    "gs1databar_limited",
    "dxfilmedge",
  ];

  public static encodeToPixmap(format: string, payload: string, scale = 4): Pixmap {
    return Pixmap._fromRaw(getWasmModule().Barcode.encodeToPixmap(format, payload, scale));
  }

  public static encodeToSvg(format: string, payload: string, scale = 4): string {
    return getWasmModule().Barcode.encodeToSvg(format, payload, scale);
  }

  public static decodePixmap(pixmap: Pixmap): DecodedBarcode[] {
    return parseDecodedBarcodes(getWasmModule().Barcode.decodePixmapJson(pixmap._raw()));
  }

  public static decodePage(page: Page): DecodedBarcode[] {
    return parseDecodedBarcodes(getWasmModule().Barcode.decodePageJson(page._raw()));
  }

  public static supportedFormats(): readonly string[] {
    return Barcode.FORMATS;
  }

  public static isSupportedFormat(format: string): boolean {
    return Barcode.FORMATS.includes(format.trim().toLowerCase());
  }
}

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
// Internal JSON mappers & helpers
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

interface RawFullAnnotJson {
  page_index: number;
  annot_index: number;
  subtype: string;
  rect: [number, number, number, number];
  inner_rect: [number, number, number, number];
  contents: string;
  rich_contents: string | null;
  author: string | null;
  subject: string | null;
  name: string | null;
  intent: string | null;
  language: string | null;
  created: string | null;
  modified: string | null;
  flags: number;
  opacity: number;
  blend_mode: string | null;
  color: number[];
  interior_color: number[];
  border_width: number;
  border_style: string;
  border_dash: number[];
  border_effect: string;
  border_intensity: number;
  line: [number, number, number, number] | null;
  line_endings: [string, string];
  leader: number;
  leader_extension: number;
  leader_offset: number;
  has_caption: boolean;
  caption_position: string;
  caption_offset: [number, number];
  callout: Array<[number, number]>;
  vertices: Array<[number, number]>;
  quads: number[][];
  ink_list: Array<Array<[number, number]>>;
  icon: string | null;
  is_open: boolean;
  has_popup: boolean;
  quadding: number;
  da_font: string;
  da_size: number;
  da_color: number[];
  default_style: string | null;
  rotation: number;
  overlay_text: string | null;
  overlay_repeat: boolean;
  has_appearance: boolean;
  appearance_state: string | null;
  has_filespec: boolean;
  filespec_name: string | null;
  filespec_mime: string | null;
  filespec_description: string | null;
}

interface RawWidgetDetailJson {
  field_name: string;
  partial_name: string;
  label: string | null;
  field_type: string | null;
  field_flags: number;
  value: string;
  choices: string[];
  default_value: string;
  max_len: number | null;
  is_read_only: boolean;
  is_required: boolean;
  is_comb: boolean;
  is_multiline: boolean;
  is_password: boolean;
  is_checked: boolean;
  is_signed: boolean;
  options: Array<{ value: string; label: string }>;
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

function flattenRects(rects: readonly RectLike[]): Float32Array {
  const out = new Float32Array(rects.length * 4);
  rects.forEach((rl, idx) => {
    const r = Rect.from(rl);
    out[idx * 4] = r.x0;
    out[idx * 4 + 1] = r.y0;
    out[idx * 4 + 2] = r.x1;
    out[idx * 4 + 3] = r.y1;
  });
  return out;
}

function serializeOcrPayload(words: readonly OcrWordInput[], language?: string): string {
  const serializedWords = words.map((w) => ({
    text: w.text,
    rect: Rect.from(w.rect).toTuple(),
    confidence: w.confidence,
  }));
  return JSON.stringify(language ? { language, words: serializedWords } : serializedWords);
}

function parseSnappedSelection(json: string): SnappedSelection {
  const raw = JSON.parse(json) as {
    start: [number, number];
    end: [number, number];
    quads: number[][];
    text: string;
  };
  return {
    start: new Point(raw.start[0] ?? 0, raw.start[1] ?? 0),
    end: new Point(raw.end[0] ?? 0, raw.end[1] ?? 0),
    quads: raw.quads.map((q) => Quad.fromArray(q)),
    text: raw.text,
  };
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
