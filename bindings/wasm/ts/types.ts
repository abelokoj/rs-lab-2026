/**
 * Shared geometry types, structured DTO interfaces, error classes, and disposable handle base
 * for `@rupdf/wasm`.
 */

const DISPOSE_SYMBOL: typeof Symbol.dispose =
  typeof Symbol.dispose === "symbol"
    ? Symbol.dispose
    : (Symbol.for("Symbol.dispose") as unknown as typeof Symbol.dispose);

/** Minimal contract of every `wasm-bindgen` exported handle. */
export interface RawWasmHandle {
  free(): void;
}

/**
 * Base class for all WASM-backed handles providing idempotent `destroy()` and TypeScript 5.2+
 * Explicit Resource Management (`using doc = ...`) via `[Symbol.dispose]()`.
 */
export abstract class DisposableHandle<T extends RawWasmHandle> implements Disposable {
  protected raw: T | null;

  protected constructor(raw: T) {
    this.raw = raw;
  }

  /** Returns `true` if the underlying WASM object has not been freed yet. */
  public get isOpen(): boolean {
    return this.raw !== null;
  }

  /** Returns the live WASM handle or throws if already destroyed. */
  protected requireRaw(): T {
    if (this.raw === null) {
      throw new Error(`${this.constructor.name} has already been destroyed`);
    }
    return this.raw;
  }

  /** Frees the underlying Rust/WASM allocation immediately. Safe to call multiple times. */
  public destroy(): void {
    const handle = this.raw;
    if (handle !== null) {
      this.raw = null;
      handle.free();
    }
  }

  /** Supports TypeScript 5.2+ `using` declarations. */
  public [DISPOSE_SYMBOL](): void {
    this.destroy();
  }
}

/**
 * Error thrown during progressive loading when the PDF requires additional byte range `[start, end)`.
 */
export class TryLaterError extends Error {
  public readonly start: number;
  public readonly end: number;

  public constructor(start: number, end: number, message?: string) {
    super(message ?? `Bytes ${start}..${end} are not yet available`);
    this.name = "TryLaterError";
    this.start = start;
    this.end = end;
  }

  /** Parses a `TRY_LATER:<start>:<end>: ...` error message emitted by `rupdf-wasm`, if present. */
  public static fromError(err: unknown): TryLaterError | null {
    const msg = err instanceof Error ? err.message : String(err);
    const match = /^TRY_LATER:(\d+):(\d+):(.*)$/.exec(msg);
    if (!match) {
      return null;
    }
    return new TryLaterError(Number(match[1]), Number(match[2]), match[3]?.trim() || msg);
  }
}

/** Re-throws `err` as {@link TryLaterError} when it carries a progressive-loading marker. */
export function rethrowMappedError(err: unknown): never {
  const tryLater = TryLaterError.fromError(err);
  if (tryLater !== null) {
    throw tryLater;
  }
  throw err instanceof Error ? err : new Error(String(err));
}

/** 2D point `[x, y]` in PDF/page coordinates. */
export class Point {
  public x: number;
  public y: number;

  public constructor(x = 0, y = 0) {
    this.x = x;
    this.y = y;
  }

  public static from(input: PointLike): Point {
    if (input instanceof Point) {
      return new Point(input.x, input.y);
    }
    return new Point(input[0] ?? 0, input[1] ?? 0);
  }

  public transform(m: Matrix): Point {
    return new Point(this.x * m.a + this.y * m.c + m.e, this.x * m.b + this.y * m.d + m.f);
  }

  public toTuple(): [number, number] {
    return [this.x, this.y];
  }
}

export type PointLike = Point | readonly [number, number] | number[];

/** 2D affine matrix `[a, b, c, d, e, f]` compatible with 6-element tuples. */
export class Matrix {
  public a: number;
  public b: number;
  public c: number;
  public d: number;
  public e: number;
  public f: number;

  public constructor(a = 1, b = 0, c = 0, d = 1, e = 0, f = 0) {
    this.a = a;
    this.b = b;
    this.c = c;
    this.d = d;
    this.e = e;
    this.f = f;
  }

  public static identity(): Matrix {
    return new Matrix(1, 0, 0, 1, 0, 0);
  }

  public static scale(sx: number, sy: number = sx): Matrix {
    return new Matrix(sx, 0, 0, sy, 0, 0);
  }

  public static translate(tx: number, ty: number): Matrix {
    return new Matrix(1, 0, 0, 1, tx, ty);
  }

  public static rotate(degrees: number): Matrix {
    const rad = (degrees * Math.PI) / 180;
    const s = Math.sin(rad);
    const c = Math.cos(rad);
    return new Matrix(c, s, -s, c, 0, 0);
  }

  public static from(input: MatrixLike): Matrix {
    if (input instanceof Matrix) {
      return new Matrix(input.a, input.b, input.c, input.d, input.e, input.f);
    }
    return new Matrix(
      input[0] ?? 1,
      input[1] ?? 0,
      input[2] ?? 0,
      input[3] ?? 1,
      input[4] ?? 0,
      input[5] ?? 0,
    );
  }

  public concat(rhs: Matrix): Matrix {
    return new Matrix(
      this.a * rhs.a + this.b * rhs.c,
      this.a * rhs.b + this.b * rhs.d,
      this.c * rhs.a + this.d * rhs.c,
      this.c * rhs.b + this.d * rhs.d,
      this.e * rhs.a + this.f * rhs.c + rhs.e,
      this.e * rhs.b + this.f * rhs.d + rhs.f,
    );
  }

  public toFloat32Array(): Float32Array {
    return new Float32Array([this.a, this.b, this.c, this.d, this.e, this.f]);
  }

  public toTuple(): [number, number, number, number, number, number] {
    return [this.a, this.b, this.c, this.d, this.e, this.f];
  }
}

export type MatrixLike =
  | Matrix
  | readonly [number, number, number, number, number, number]
  | Float32Array
  | number[];

/** Axis-aligned rectangle `[x0, y0, x1, y1]`. */
export class Rect {
  public x0: number;
  public y0: number;
  public x1: number;
  public y1: number;

  public constructor(x0 = 0, y0 = 0, x1 = 0, y1 = 0) {
    this.x0 = x0;
    this.y0 = y0;
    this.x1 = x1;
    this.y1 = y1;
  }

  public static from(input: RectLike): Rect {
    if (input instanceof Rect) {
      return new Rect(input.x0, input.y0, input.x1, input.y1);
    }
    return new Rect(input[0] ?? 0, input[1] ?? 0, input[2] ?? 0, input[3] ?? 0);
  }

  public get width(): number {
    return Math.max(0, this.x1 - this.x0);
  }

  public get height(): number {
    return Math.max(0, this.y1 - this.y0);
  }

  public get isEmpty(): boolean {
    return this.x0 >= this.x1 || this.y0 >= this.y1;
  }

  public transform(m: Matrix): Rect {
    if (this.isEmpty) {
      return new Rect(this.x0, this.y0, this.x1, this.y1);
    }
    const pts = [
      new Point(this.x0, this.y0).transform(m),
      new Point(this.x1, this.y0).transform(m),
      new Point(this.x0, this.y1).transform(m),
      new Point(this.x1, this.y1).transform(m),
    ];
    return new Rect(
      Math.min(pts[0]!.x, pts[1]!.x, pts[2]!.x, pts[3]!.x),
      Math.min(pts[0]!.y, pts[1]!.y, pts[2]!.y, pts[3]!.y),
      Math.max(pts[0]!.x, pts[1]!.x, pts[2]!.x, pts[3]!.x),
      Math.max(pts[0]!.y, pts[1]!.y, pts[2]!.y, pts[3]!.y),
    );
  }

  public toFloat32Array(): Float32Array {
    return new Float32Array([this.x0, this.y0, this.x1, this.y1]);
  }

  public toTuple(): [number, number, number, number] {
    return [this.x0, this.y0, this.x1, this.y1];
  }
}

export type RectLike = Rect | readonly [number, number, number, number] | Float32Array | number[];

/** Arbitrary four-corner quadrilateral `(ul, ur, ll, lr)`. */
export class Quad {
  public readonly ul: Point;
  public readonly ur: Point;
  public readonly ll: Point;
  public readonly lr: Point;

  public constructor(
    ulX: number,
    ulY: number,
    urX: number,
    urY: number,
    llX: number,
    llY: number,
    lrX: number,
    lrY: number,
  ) {
    this.ul = new Point(ulX, ulY);
    this.ur = new Point(urX, urY);
    this.ll = new Point(llX, llY);
    this.lr = new Point(lrX, lrY);
  }

  public static from(input: QuadLike): Quad {
    if (input instanceof Quad) {
      return new Quad(
        input.ul.x,
        input.ul.y,
        input.ur.x,
        input.ur.y,
        input.ll.x,
        input.ll.y,
        input.lr.x,
        input.lr.y,
      );
    }
    return Quad.fromArray(input);
  }

  public static fromArray(arr: readonly number[]): Quad {
    return new Quad(
      arr[0] ?? 0,
      arr[1] ?? 0,
      arr[2] ?? 0,
      arr[3] ?? 0,
      arr[4] ?? 0,
      arr[5] ?? 0,
      arr[6] ?? 0,
      arr[7] ?? 0,
    );
  }

  public static fromRect(r: Rect): Quad {
    return new Quad(r.x0, r.y0, r.x1, r.y0, r.x0, r.y1, r.x1, r.y1);
  }

  public toRect(): Rect {
    return new Rect(
      Math.min(this.ul.x, this.ur.x, this.ll.x, this.lr.x),
      Math.min(this.ul.y, this.ur.y, this.ll.y, this.lr.y),
      Math.max(this.ul.x, this.ur.x, this.ll.x, this.lr.x),
      Math.max(this.ul.y, this.ur.y, this.ll.y, this.lr.y),
    );
  }

  public toTuple(): [number, number, number, number, number, number, number, number] {
    return [this.ul.x, this.ul.y, this.ur.x, this.ur.y, this.ll.x, this.ll.y, this.lr.x, this.lr.y];
  }
}

export type QuadLike = Quad | readonly number[];

export type PageBoxName =
  | "MediaBox"
  | "CropBox"
  | "BleedBox"
  | "TrimBox"
  | "ArtBox"
  | "media"
  | "crop"
  | "bleed"
  | "trim"
  | "art";

export interface LinkTarget {
  kind: string;
  uri: string | null;
  page: number | null;
  view: string | null;
  x: number | null;
  y: number | null;
  zoom: number | null;
  area: Rect | null;
}

export interface LinkInfo {
  bounds: Rect;
  uri: string;
  target: LinkTarget;
}

export interface Outline {
  title: string;
  open: boolean;
  uri: string | null;
  target: LinkTarget | null;
  down: Outline[];
}

export interface OutlineInput {
  title: string;
  page?: number;
  uri?: string;
  open?: boolean;
  bold?: boolean;
  italic?: boolean;
  children?: OutlineInput[];
}

export interface SearchHit {
  page: number;
  quads: Quad[];
}

export interface SnappedSelection {
  start: Point;
  end: Point;
  quads: Quad[];
  text: string;
}

export interface CompareReport {
  equal: boolean;
  pageCountA: number;
  pageCountB: number;
  differingPages: number[];
}

export interface ValidationViolation {
  standard: string;
  clause: string;
  message: string;
}

export interface ValidationReport {
  conformant: boolean;
  violations: ValidationViolation[];
}

export interface AuditCategory {
  category: string;
  objectCount: number;
  totalBytes: number;
}

export interface AuditReport {
  fileBytes: number;
  totalObjects: number;
  reachableObjects: number;
  unusedObjects: number;
  unusedBytes: number;
  categories: AuditCategory[];
}

export interface LayerInfo {
  index: number;
  name: string;
  visible: boolean;
  locked: boolean;
}

export interface EmbeddedFileInfo {
  name: string;
  filename: string;
  mimeType: string | null;
  description: string | null;
  size: number;
}

export interface InvoiceInfo {
  standard: string;
  profile: string;
  filename: string;
  invoiceNumber: string | null;
  issueDate: string | null;
  sellerName: string | null;
  buyerName: string | null;
  currency: string | null;
  grandTotal: string | null;
  duePayable: string | null;
  checksumMatches: boolean | null;
  xml: string;
}

export interface OcrWordInput {
  text: string;
  rect: RectLike;
  confidence?: number;
}

export interface SignatureReport {
  fieldName: string;
  subfilter: string;
  signerName: string | null;
  reason: string | null;
  location: string | null;
  digestMatches: boolean;
  signatureValid: boolean;
  isValid: boolean;
  hasLaterChanges: boolean;
}

export interface WidgetSignatureCheck {
  isSigned: boolean;
  isValid: boolean;
  digestMatches: boolean;
  signatureValid: boolean;
  certificateTrusted: boolean;
  hasLaterChanges: boolean;
  signerName: string | null;
  reason: string | null;
  location: string | null;
}

export interface WidgetOption {
  value: string;
  label: string;
}

export interface TextWidgetCharLayout {
  ch: string;
  index: number;
  rect: Rect;
}

export interface TextWidgetLineLayout {
  index: number;
  text: string;
  rect: Rect;
  chars: TextWidgetCharLayout[];
}

export interface TextWidgetLayout {
  rect: Rect;
  lines: TextWidgetLineLayout[];
}

export interface AnnotationBorder {
  width: number;
  style: string;
  dashPattern: number[];
  effect: string;
  intensity: number;
}

export interface DefaultAppearanceInfo {
  font: string;
  size: number;
  color: number[];
}

export interface AnnotationFilespecInfo {
  filename: string;
  mimeType: string | null;
  description: string | null;
}

export interface AnnotationReviewInfo {
  author: string;
  state: string;
  modified: string | null;
}

export interface AnnotationInfo {
  subtype: string;
  rect: Rect;
  contents: string;
  flags: number;
  opacity: number;
  color: number[];
  interiorColor: number[];
  isWidget: boolean;
  fieldName: string | null;
  fieldType: string | null;
  fieldValue: string | null;
  isSigned: boolean;
}

export interface StoryPlacement {
  more: boolean;
  filled: Rect;
  scale: number;
}

export interface PathSegment {
  op: "M" | "L" | "C" | "Z";
  coords: number[];
}

export interface TextGlyphInfo {
  fontName: string;
  matrix: Matrix;
  glyph: number;
  unicode: number;
  wmode: number;
}

export interface StructuredTextChar {
  c: number;
  origin: Point;
  quad: Quad;
  size: number;
  argb: number;
  fontName: string;
  bidi: number;
}

export interface StructuredTextLine {
  bbox: Rect;
  wmode: number;
  dir: Point;
  chars: StructuredTextChar[];
}

export interface StructuredTextBlock {
  kind: "text" | "image" | "table" | "structure" | "vector";
  bbox: Rect;
  lines: StructuredTextLine[];
  structureName: string | null;
  children: StructuredTextBlock[];
}

/** Visitor interface for {@link StructuredText.walk}. */
export interface StructuredTextWalker {
  onImageBlock?(bbox: Rect): void;
  beginTextBlock?(bbox: Rect): void;
  endTextBlock?(): void;
  beginLine?(bbox: Rect, wmode: number, dir: Point): void;
  endLine?(): void;
  onChar(
    c: number,
    origin: Point,
    fontName: string,
    size: number,
    quad: Quad,
    argb: number,
    bidi: number,
  ): void;
  beginStructure?(name: string, bbox: Rect): void;
  endStructure?(): void;
}

export interface DecodedBarcode {
  format: string;
  text: string;
  quad: Quad;
  orientationDegrees: number;
  errorsCorrected: number;
}

export interface OcrWord {
  text: string;
  bounds: Rect;
  confidence: number;
}

export interface OcrResult {
  text: string;
  meanConfidence: number;
  skewDegrees: number;
  words: OcrWord[];
}

/** Shape of the compiled `wasm-bindgen` JS glue module (`../pkg/rupdf_wasm.js`). */
export interface WasmBindingsModule {
  default?: (input?: unknown) => Promise<{ memory: WebAssembly.Memory }>;
  memory?: WebAssembly.Memory;
  version(): string;
  Cookie: new () => RawCookie;
  Archive: {
    new (): RawArchive;
    fromBytes(bytes: Uint8Array): RawArchive;
  };
  ColorParams: new (ri: number, bp: boolean, op: number) => RawWasmHandle & {
    renderingIntent(): number;
    blackPoint(): boolean;
    overprint(): number;
  };
  ColorSpace: {
    deviceGray(): RawWasmHandle & RawColorSpace;
    deviceRGB(): RawWasmHandle & RawColorSpace;
    deviceBGR(): RawWasmHandle & RawColorSpace;
    deviceCMYK(): RawWasmHandle & RawColorSpace;
    fromIcc(profile: Uint8Array, components: number): RawWasmHandle & RawColorSpace;
  };
  Pixmap: new (cs: RawWasmHandle, x: number, y: number, w: number, h: number, alpha: boolean) => RawPixmap;
  Font: {
    new (bytes: Uint8Array, index: number): RawFont;
    fromName(name: string): RawFont;
  };
  Image: {
    new (bytes: Uint8Array): RawImage;
    fromPixmap(pixmap: RawPixmap): RawImage;
  };
  Shade: {
    createAxial(
      cs: RawWasmHandle,
      x0: number,
      y0: number,
      x1: number,
      y1: number,
      startColor: Float32Array,
      endColor: Float32Array,
      extendStart: boolean,
      extendEnd: boolean,
    ): RawShade;
  };
  Path: new () => RawPath;
  StrokeState: new (
    startCap: number,
    dashCap: number,
    endCap: number,
    lineJoin: number,
    lineWidth: number,
    miterLimit: number,
    dashPhase: number,
    dashes: Float32Array,
  ) => RawStrokeState;
  Text: new () => RawText;
  DrawDevice: new (pixmap: RawPixmap) => RawDrawDevice;
  DisplayListDevice: new (bounds: Float32Array) => RawDisplayListDevice;
  BBoxDevice: new () => RawBBoxDevice;
  Buffer: {
    new (capacity: number): RawBuffer;
    fromBytes(bytes: Uint8Array): RawBuffer;
  };
  DisplayList: new (mediabox: Float32Array) => RawDisplayList;
  Document: {
    openDocument(bytes: Uint8Array, magic?: string): RawDocument;
    openProgressive(bytes: Uint8Array, totalLen: number, ranges: Uint32Array, magic?: string): RawDocument;
  };
  ProgressiveDocument: new (totalLen: number, magic?: string) => RawProgressiveDocument;
  DocumentWriter: new (format: string, options?: string) => RawDocumentWriter;
  PDFDocument: {
    new (): RawPDFDocument;
    openDocument(bytes: Uint8Array): RawPDFDocument;
  };
  Story: new (html: string, userCss?: string, em?: number) => RawStory;
  Barcode: {
    encodeToPixmap(format: string, payload: string, scale: number): RawPixmap;
    encodeToSvg(format: string, payload: string, scale: number): string;
    decodePixmapJson(pixmap: RawPixmap): string;
    decodePageJson(page: RawPage): string;
  };
  OcrEngine: new () => RawOcrEngine;
}

export interface RawCookie extends RawWasmHandle {
  abort(): void;
  isAborted(): boolean;
}

export interface RawArchive extends RawWasmHandle {
  countEntries(): number;
  listEntriesJson(): string;
  hasEntry(name: string): boolean;
  readEntry(name: string): Uint8Array;
  addEntry(name: string, data: Uint8Array): void;
}

export interface RawColorSpace extends RawWasmHandle {
  getNumberOfComponents(): number;
  getName(): string;
}

export interface RawPixmap extends RawWasmHandle {
  clear(value: number): void;
  clearWithValue(value: number): void;
  getX(): number;
  getY(): number;
  getWidth(): number;
  getHeight(): number;
  getNumberOfComponents(): number;
  getAlpha(): boolean;
  getStride(): number;
  getBounds(): Int32Array;
  getColorSpace(): RawColorSpace;
  getXResolution(): number;
  getYResolution(): number;
  getResolution(): Float32Array;
  setResolution(xres: number, yres: number): void;
  getSample(x: number, y: number, channel: number): number;
  setSample(x: number, y: number, channel: number, value: number): void;
  getPixel(x: number, y: number): Uint8Array;
  getPixels(): Uint8Array;
  asRgbaBytes(): Uint8Array;
  prepareRgbaView(): number;
  rgbaViewLength(): number;
  gamma(gamma: number): void;
  invert(): void;
  invertLuminance(): void;
  tint(blackRgb: number, whiteRgb: number): void;
  deskew(): RawPixmap;
  autowarp(): RawPixmap | undefined;
  scale(dstWidth: number, dstHeight: number): RawPixmap;
  subsample(shift: number): RawPixmap;
  crop(x0: number, y0: number, x1: number, y1: number): RawPixmap;
  toOpaque(): RawPixmap;
  convertToColorSpace(cs: RawColorSpace, alpha: boolean): RawPixmap;
  asPNG(): Uint8Array;
  asJPEG(quality: number): Uint8Array;
  asPAM(): Uint8Array;
  asPNM(): Uint8Array;
}

export interface RawFont extends RawWasmHandle {
  getName(): string;
  isBold(): boolean;
  isItalic(): boolean;
  isSerif(): boolean;
  isMonospace(): boolean;
  getGlyphCount(): number;
  getBBox(): Float32Array;
  encodeCharacter(unicode: number): number;
  advanceGlyph(glyphId: number, vertical: boolean): number;
  measureText(text: string, fontSize: number): number;
}

export interface RawImage extends RawWasmHandle {
  getWidth(): number;
  getHeight(): number;
  getBitsPerComponent(): number;
  getNumberOfComponents(): number;
  getColorSpace(): RawColorSpace;
  getMask(): boolean;
  toPixmap(): RawPixmap;
}

export interface RawShade extends RawWasmHandle {
  getBounds(): Float32Array;
}

export interface RawPath extends RawWasmHandle {
  moveTo(x: number, y: number): void;
  lineTo(x: number, y: number): void;
  curveTo(cx1: number, cy1: number, cx2: number, cy2: number, ex: number, ey: number): void;
  quadTo(cx: number, cy: number, ex: number, ey: number): void;
  rect(x0: number, y0: number, x1: number, y1: number): void;
  closePath(): void;
  transform(matrix: Float32Array): void;
  getBounds(): Float32Array;
  getStrokedBounds(stroke: RawStrokeState): Float32Array;
  segmentsJson(): string;
}

export interface RawStrokeState extends RawWasmHandle {
  getLineWidth(): number;
  getStartCap(): number;
  getDashCap(): number;
  getEndCap(): number;
  getLineJoin(): number;
  getMiterLimit(): number;
  getDashPhase(): number;
  getDashes(): Float32Array;
}

export interface RawText extends RawWasmHandle {
  showString(font: RawFont, matrix: Float32Array, content: string, vertical: boolean): void;
  getBounds(): Float32Array;
  walkJson(): string;
}

export interface RawDevice extends RawWasmHandle {
  fillPath(path: RawPath, evenOdd: boolean, ctm: Float32Array, cs: RawColorSpace, color: Float32Array, alpha: number): void;
  strokePath(path: RawPath, stroke: RawStrokeState, ctm: Float32Array, cs: RawColorSpace, color: Float32Array, alpha: number): void;
  clipPath(path: RawPath, evenOdd: boolean, ctm: Float32Array): void;
  clipStrokePath(path: RawPath, stroke: RawStrokeState, ctm: Float32Array): void;
  fillText(text: RawText, ctm: Float32Array, cs: RawColorSpace, color: Float32Array, alpha: number): void;
  strokeText(text: RawText, stroke: RawStrokeState, ctm: Float32Array, cs: RawColorSpace, color: Float32Array, alpha: number): void;
  clipText(text: RawText, ctm: Float32Array): void;
  clipStrokeText(text: RawText, stroke: RawStrokeState, ctm: Float32Array): void;
  ignoreText(text: RawText, ctm: Float32Array): void;
  fillImage(image: RawImage, ctm: Float32Array, alpha: number, params: RawWasmHandle): void;
  fillImageMask(image: RawImage, ctm: Float32Array, cs: RawColorSpace, color: Float32Array, alpha: number): void;
  clipImageMask(image: RawImage, ctm: Float32Array): void;
  fillShade(shade: RawShade, ctm: Float32Array, alpha: number, params: RawWasmHandle): void;
  popClip(): void;
  beginMask(area: Float32Array, luminosity: boolean, cs: RawColorSpace | undefined, background: Float32Array): void;
  endMask(): void;
  beginGroup(area: Float32Array, isolated: boolean, knockout: boolean, blendMode: number, alpha: number): void;
  endGroup(): void;
  beginTile(view: Float32Array, bbox: Float32Array, xstep: number, ystep: number, ctm: Float32Array, id: number): void;
  endTile(): void;
  beginLayer(name: string): void;
  endLayer(): void;
  beginStructure(standard: string, raw: string, index: number): void;
  endStructure(): void;
  close(): void;
}

export interface RawDrawDevice extends RawWasmHandle {
  asDevice(): RawDevice;
  close(): void;
}

export interface RawDisplayListDevice extends RawWasmHandle {
  asDevice(): RawDevice;
  finish(): RawDisplayList;
}

export interface RawBBoxDevice extends RawWasmHandle {
  asDevice(): RawDevice;
  getRect(): Float32Array;
}

export interface RawBuffer extends RawWasmHandle {
  getLength(): number;
  isEmpty(): boolean;
  writeBytes(bytes: Uint8Array): void;
  writeLine(line: string): void;
  writeByte(byte: number): void;
  readByte(index: number): number;
  truncate(len: number): void;
  clear(): void;
  asUint8Array(): Uint8Array;
  asString(): string;
  ptr(): number;
}

export interface RawDisplayList extends RawWasmHandle {
  getBounds(): Float32Array;
  getEventCount(): number;
  run(device: RawDevice, matrix: Float32Array): void;
  toPixmap(matrix: Float32Array, cs: RawColorSpace, alpha: boolean): RawPixmap;
  toStructuredText(options?: string): RawStructuredText;
}

export interface RawStructuredText extends RawWasmHandle {
  searchJson(needle: string): string;
  highlightJson(ax: number, ay: number, bx: number, by: number): string;
  copy(ax: number, ay: number, bx: number, by: number, mode: number): string;
  copyArea(x0: number, y0: number, x1: number, y1: number): string;
  snapSelectionJson(ax: number, ay: number, bx: number, by: number, mode: number): string;
  asText(): string;
  asHTML(): string;
  asXHTML(): string;
  asXML(): string;
  asJSON(): string;
  asMarkdown(): string;
  asCSV(): string;
  walkJson(): string;
}

export interface RawOutlineIterator extends RawWasmHandle {
  itemJson(): string | undefined;
  next(): number;
  prev(): number;
  up(): number;
  down(): number;
  insert(title: string, uri: string | undefined, page: number, isOpen: boolean): void;
  delete(): void;
}

export interface RawLink extends RawWasmHandle {
  getBounds(): Float32Array;
  getURI(): string;
  isExternal(): boolean;
  resolveJson(): string;
  resolvePage(): number;
  setBounds(rect: Float32Array): void;
  setURI(uri: string): void;
  toObject(): RawPDFObject;
}

export interface RawPage extends RawWasmHandle {
  getBounds(): Float32Array;
  getIndex(): number;
  getTransform(): Float32Array;
  toPixmap(matrix: Float32Array, cs: RawColorSpace, alpha: boolean, showExtras: boolean): RawPixmap;
  toDisplayList(showExtras: boolean): RawDisplayList;
  toStructuredText(options?: string): RawStructuredText;
  run(device: RawDevice, matrix: Float32Array, showExtras: boolean): void;
  runPageContents(device: RawDevice, matrix: Float32Array): void;
  runPageAnnots(device: RawDevice, matrix: Float32Array): void;
  runPageWidgets(device: RawDevice, matrix: Float32Array): void;
  getLinksJson(): string;
  createLink(bounds: Float32Array, uri: string): RawLink;
  deleteLink(link: RawLink): void;
  searchJson(needle: string): string;
  snapSelectionJson(ax: number, ay: number, bx: number, by: number, mode: number): string;
  asPDF(): RawPDFPage;
}

export interface RawDocument extends RawWasmHandle {
  needsPassword(): boolean;
  authenticatePassword(password: string): boolean;
  isEncrypted(): boolean;
  isUnencryptedPDF(): boolean;
  getFormat(): string;
  countPages(): number;
  loadPage(index: number): RawPage;
  isReflowable(): boolean;
  layout(width: number, height: number, em: number): void;
  getMetaData(key: string): string | undefined;
  setMetaData(key: string, value?: string): void;
  isPDF(): boolean;
  asPDF(): RawPDFDocument;
  hasPermission(permission: string): boolean;
  loadOutlineJson(): string;
  outlineIterator(): RawOutlineIterator;
  getPageLabel(pageIndex: number): string | undefined;
  resolveLink(uri: string): number;
  makeBookmark(pageIndex: number): number;
  findBookmark(bookmark: number): number;
  searchAllJson(needle: string, ignoreCase: boolean, wholeWords: boolean): string;
  takeWarningsJson(): string;
  compareJson(other: RawDocument, dpi: number): string;
  convertToBuffer(format: string, options?: string): Uint8Array;
  bake(): void;
}

export interface RawProgressiveDocument extends RawWasmHandle {
  appendRange(offset: number, chunk: Uint8Array): void;
  receivedBytes(): number;
  isComplete(): boolean;
  tryOpen(): RawDocument;
}

export interface RawDocumentWriter extends RawWasmHandle {
  beginPage(mediabox: Float32Array): RawDevice;
  endPage(): void;
  addPage(list: RawDisplayList): void;
  close(): Uint8Array;
}

export interface RawPDFObject extends RawWasmHandle {
  getKind(): number;
  isIndirect(): boolean;
  asIndirect(): number;
  asGeneration(): number;
  asBoolean(): boolean;
  asInteger(): number;
  asNumber(): number;
  asString(): string;
  asByteString(): Uint8Array;
  resolve(): RawPDFObject;
  size(): number;
  hasKey(key: string): boolean;
  getKeysJson(): string;
  get(key: string): RawPDFObject;
  getIndex(index: number): RawPDFObject;
  put(key: string, value: RawPDFObject): void;
  putIndex(index: number, value: RawPDFObject): void;
  push(value: RawPDFObject): void;
  insertIndex(index: number, value: RawPDFObject): void;
  deleteKey(key: string): void;
  deleteIndex(index: number): void;
  readStream(raw: boolean): Uint8Array;
  writeStream(data: Uint8Array, raw: boolean): void;
  print(tight: boolean): string;
}

export interface RawPDFGraftMap extends RawWasmHandle {
  graftPage(dst: RawPDFDocument, dstAt: number, srcPage: number): void;
  graftObject(dst: RawPDFDocument, obj: RawPDFObject): RawPDFObject;
}

export interface RawPDFAnnotation extends RawWasmHandle {
  infoJson(): string;
  detailJson(): string;
  getObject(): RawPDFObject;
  isWidget(): boolean;
  asWidget(): RawPDFWidget;
  setContents(contents: string): void;
  setRichContents(xhtml: string): void;
  setRect(rect: Float32Array): void;
  setFlags(flags: number): void;
  setOpacity(opacity: number): void;
  setBlendMode(mode?: string): void;
  setColor(color: Float32Array): void;
  clearColor(): void;
  setInteriorColor(color: Float32Array): void;
  clearInteriorColor(): void;
  setBorderWidth(width: number): void;
  setBorderFull(width: number, style: string, dashes: Float32Array, cloudyIntensity: number): void;
  setAuthor(author: string): void;
  setSubject(subject: string): void;
  setName(name: string): void;
  setIntent(intent?: string): void;
  setLanguage(lang: string): void;
  setModificationDate(dateStr: string): void;
  setCreationDate(dateStr: string): void;
  setLine(x0: number, y0: number, x1: number, y1: number): void;
  setLineEndings(start: string, end: string): void;
  setLineDetails(
    leader: number,
    leaderExtension: number,
    leaderOffset: number,
    captionPos: string | undefined,
    captionDx: number,
    captionDy: number,
  ): void;
  setCallout(flatPoints: Float32Array): void;
  setVertices(flatPoints: Float32Array): void;
  setQuadPoints(flatQuads: Float32Array): void;
  setInkListJson(strokesJson: string): void;
  setIcon(icon: string): void;
  setOpen(isOpen: boolean): void;
  setPopup(rect: Float32Array, isOpen: boolean): RawPDFAnnotation;
  getPopup(): RawPDFAnnotation | undefined;
  setQuadding(quadding: number): void;
  setDefaultAppearance(font: string, size: number, color: Float32Array): void;
  setDefaultStyle(css: string): void;
  setLinkURI(uri: string): void;
  setLinkPage(page: number, x: number, y: number, zoom: number): void;
  getLink(): RawLink | undefined;
  setFilespec(filename: string, data: Uint8Array, mimeType?: string, description?: string): void;
  extractFilespec(): Uint8Array;
  setOverlay(text: string | undefined, repeat: boolean): void;
  setStampImage(imageBytes: Uint8Array): void;
  setRotation(degrees: number): void;
  setAppearanceState(stateName?: string): void;
  getAppearance(kind: string, stateName?: string): RawPDFObject;
  setAppearance(formXObject: RawPDFObject): void;
  clearAppearance(): void;
  transform(matrix: Float32Array): void;
  getEventScript(eventKey: string): string | undefined;
  setEventScript(eventKey: string, script?: string): void;
  applyRedaction(blackBoxes: boolean): void;
  update(): boolean;
  toDisplayList(): RawDisplayList;
  toPixmap(matrix: Float32Array, cs: RawColorSpace, alpha: boolean): RawPixmap;
  run(device: RawDevice, matrix: Float32Array): void;
  addReply(contents: string, author?: string): RawPDFAnnotation;
  getReplyIndicesJson(): string;
  addReview(author: string, stateName: string): void;
  getReviewsJson(model: string): string;
}

export interface RawPDFWidget extends RawWasmHandle {
  infoJson(): string;
  widgetDetailJson(): string;
  asAnnotation(): RawPDFAnnotation;
  getObject(): RawPDFObject;
  setValue(value: string): void;
  setTextValue(value: string): void;
  setChoiceValueJson(valuesJson: string): void;
  toggle(): boolean;
  setFieldFlags(flags: number): void;
  setReadOnly(readOnly: boolean): void;
  setLabel(label: string): void;
  setMaxLen(maxLen: number): void;
  setOptionsJson(optionsJson: string): void;
  signPkcs12(pkcs12: Uint8Array, password: string, reason?: string, location?: string): void;
  clearSignature(): void;
  verifyJson(): string;
  layoutTextWidgetJson(): string;
  update(): boolean;
}

export interface RawPDFPage extends RawWasmHandle {
  asPage(): RawPage;
  getBounds(): Float32Array;
  getPageBox(boxName: string): Float32Array;
  setPageBox(boxName: string, rect: Float32Array): void;
  getRotation(): number;
  setRotation(degrees: number): void;
  getTransform(): Float32Array;
  getObject(): RawPDFObject;
  toPixmap(matrix: Float32Array, cs: RawColorSpace, alpha: boolean, showExtras: boolean): RawPixmap;
  toDisplayList(showExtras: boolean): RawDisplayList;
  toStructuredText(options?: string): RawStructuredText;
  run(device: RawDevice, matrix: Float32Array, showExtras: boolean): void;
  countAnnotations(): number;
  getAnnotation(index: number): RawPDFAnnotation;
  createAnnotation(subtype: string, rect: Float32Array): RawPDFAnnotation;
  deleteAnnotation(annot: RawPDFAnnotation): void;
  createWidget(name: string, fieldType: string, rect: Float32Array): RawPDFWidget;
  countLinks(): number;
  getLink(index: number): RawLink;
  createLink(bounds: Float32Array, uri: string): RawLink;
  deleteLink(link: RawLink): void;
  applyRedactions(blackBoxes: boolean): void;
  redactRects(flatRects: Float32Array, overlayText?: string): void;
  addOcrLayerJson(wordsJson: string): void;
  update(): boolean;
}

export interface RawPDFDocument extends RawWasmHandle {
  asDocument(): RawDocument;
  isPDF(): boolean;
  countPages(): number;
  loadPage(index: number): RawPDFPage;
  findPage(objNum: number): number;
  countObjects(): number;
  createObject(): RawPDFObject;
  deleteObject(objNum: number): void;
  getObject(objNum: number, generation: number): RawPDFObject;
  getTrailer(): RawPDFObject;
  getRoot(): RawPDFObject;
  getInfo(): RawPDFObject;
  getVersion(): string;
  setVersion(version: string): void;
  insertPage(at: number, width: number, height: number, rotate: number): RawPDFObject;
  addPage(mediabox: Float32Array, rotate: number, resources?: RawPDFObject, contents?: Uint8Array): RawPDFObject;
  deletePage(at: number): void;
  movePage(fromIndex: number, toIndex: number): void;
  rearrangePages(order: Uint32Array): void;
  saveToBuffer(options?: string): Uint8Array;
  save(options?: string): Uint8Array;
  newNull(): RawPDFObject;
  newBoolean(v: boolean): RawPDFObject;
  newInteger(v: number): RawPDFObject;
  newReal(v: number): RawPDFObject;
  newString(v: string): RawPDFObject;
  newByteString(bytes: Uint8Array): RawPDFObject;
  newName(v: string): RawPDFObject;
  newArray(): RawPDFObject;
  newDictionary(): RawPDFObject;
  newIndirect(objNum: number, generation: number): RawPDFObject;
  addObject(obj: RawPDFObject): RawPDFObject;
  addStream(data: Uint8Array, dict: RawPDFObject): RawPDFObject;
  addRawStream(rawData: Uint8Array, dict: RawPDFObject): RawPDFObject;
  addImage(image: RawImage): RawPDFObject;
  addSimpleFont(font: RawFont, encoding?: string): RawPDFObject;
  addFont(font: RawFont): RawPDFObject;
  addCJKFont(font: RawFont, ordering: string, wmode: number): RawPDFObject;
  newGraftMap(): RawPDFGraftMap;
  graftObject(obj: RawPDFObject): RawPDFObject;
  graftPage(dstAt: number, src: RawPDFDocument, srcPage: number): void;
  mergePages(src: RawPDFDocument, pages: Uint32Array, dstAt: number): void;
  hasPermission(permission: string): boolean;
  needsPassword(): boolean;
  authenticatePassword(password: string): boolean;
  isEncrypted(): boolean;
  wasRepaired(): boolean;
  canBeSavedIncrementally(): boolean;
  enableJournal(): void;
  beginOperation(name: string): void;
  endOperation(): void;
  canUndo(): boolean;
  canRedo(): boolean;
  undoName(): string | undefined;
  redoName(): string | undefined;
  undo(): boolean;
  redo(): boolean;
  hasUnsavedChanges(): boolean;
  hasAcroForm(): boolean;
  hasXFA(): boolean;
  createWidget(pageIndex: number, name: string, fieldType: string, rect: Float32Array): RawPDFWidget;
  findWidget(name: string): RawPDFWidget | undefined;
  calculate(): void;
  bake(bakeAnnots: boolean, bakeWidgets: boolean): void;
  bakeWithCookie(bakeAnnots: boolean, bakeWidgets: boolean, cookie: RawCookie): void;
  applyRedactions(blackBoxes: boolean): void;
  redactRects(pageIndex: number, flatRects: Float32Array, overlayText?: string): void;
  processContents(mode: number): void;
  rewriteImages(targetDpi: number, jpegQuality: number): void;
  subsetFonts(): void;
  deduplicate(): void;
  recolorAll(target: string): void;
  trim(boxName?: string): void;
  poster(cols: number, rows: number): void;
  auditJson(topN: number): string;
  exportXfdf(): string;
  importXfdf(xml: string): void;
  exportFdf(): Uint8Array;
  importFdf(data: Uint8Array): void;
  attachFile(
    filename: string,
    description: string | undefined,
    mimeType: string | undefined,
    relationship: string | undefined,
    data: Uint8Array,
  ): void;
  countEmbeddedFiles(): number;
  getEmbeddedFilesJson(): string;
  extractEmbeddedFile(name: string): Uint8Array;
  deleteEmbeddedFile(name: string): boolean;
  setCollection(viewMode?: string, initialDoc?: string): void;
  extractInvoiceJson(): string | undefined;
  embedInvoice(xml: Uint8Array, standard?: string, profile?: string): void;
  addOcrLayerJson(pageIndex: number, wordsJson: string): void;
  setOutlineJson(outlineJson: string): void;
  countLayers(): number;
  getLayersJson(): string;
  isLayerVisible(index: number): boolean;
  setLayerVisible(index: number, visible: boolean): void;
  signPkcs12(
    pkcs12: Uint8Array,
    password: string,
    fieldName?: string,
    reason?: string,
    location?: string,
  ): void;
  verifySignaturesJson(): string;
  clearSignatures(fieldName?: string): void;
  validateJson(pdfa?: string, pdfua?: string): string;
}

export interface RawStory extends RawWasmHandle {
  place(where: Float32Array): Float32Array;
  placeFitted(where: Float32Array, fitMode: number, least: number, most: number): Float32Array;
  draw(device: RawDevice, matrix: Float32Array): void;
  advance(): boolean;
  isFinished(): boolean;
  reset(): void;
  appendBodyElement(tag: string, text?: string, styleProp?: string, styleVal?: string): void;
}

export interface RawOcrEngine extends RawWasmHandle {
  recognizePixmapJson(pixmap: RawPixmap, language?: string): string;
}
