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

  public transform(m: Matrix): Point {
    return new Point(this.x * m.a + this.y * m.c + m.e, this.x * m.b + this.y * m.d + m.f);
  }

  public toTuple(): [number, number] {
    return [this.x, this.y];
  }
}

/** 2D affine matrix `[a, b, c, d, e, f]` compatible with `mupdf.js` 6-element tuples. */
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

export type MatrixLike = Matrix | readonly [number, number, number, number, number, number] | Float32Array;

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

export interface Link {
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

export interface SearchHit {
  page: number;
  quads: Quad[];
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

export interface RawColorSpace extends RawWasmHandle {
  getNumberOfComponents(): number;
  getName(): string;
}

export interface RawPixmap extends RawWasmHandle {
  clear(value: number): void;
  getX(): number;
  getY(): number;
  getWidth(): number;
  getHeight(): number;
  getNumberOfComponents(): number;
  getAlpha(): boolean;
  getStride(): number;
  getBounds(): Int32Array;
  getPixels(): Uint8Array;
  asRgbaBytes(): Uint8Array;
  prepareRgbaView(): number;
  rgbaViewLength(): number;
  gamma(gamma: number): void;
  invert(): void;
  invertLuminance(): void;
  tint(blackRgb: number, whiteRgb: number): void;
  setResolution(xres: number, yres: number): void;
  asPNG(): Uint8Array;
  asJPEG(quality: number): Uint8Array;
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
}

export interface RawImage extends RawWasmHandle {
  getWidth(): number;
  getHeight(): number;
  getBitsPerComponent(): number;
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
}

export interface RawText extends RawWasmHandle {
  showString(font: RawFont, matrix: Float32Array, content: string, vertical: boolean): void;
  getBounds(): Float32Array;
  walkJson(): string;
}

export interface RawDevice extends RawWasmHandle {
  fillPath(path: RawPath, evenOdd: boolean, ctm: Float32Array, cs: RawColorSpace, color: Float32Array, alpha: number): void;
  strokePath(path: RawPath, stroke: RawStrokeState, ctm: Float32Array, cs: RawColorSpace, color: Float32Array, alpha: number): void;
  fillText(text: RawText, ctm: Float32Array, cs: RawColorSpace, color: Float32Array, alpha: number): void;
  fillImage(image: RawImage, ctm: Float32Array, alpha: number, params: RawWasmHandle): void;
  fillShade(shade: RawShade, ctm: Float32Array, alpha: number, params: RawWasmHandle): void;
  popClip(): void;
  beginGroup(area: Float32Array, isolated: boolean, knockout: boolean, blendMode: number, alpha: number): void;
  endGroup(): void;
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

export interface RawPage extends RawWasmHandle {
  getBounds(): Float32Array;
  getIndex(): number;
  toPixmap(matrix: Float32Array, cs: RawColorSpace, alpha: boolean, showExtras: boolean): RawPixmap;
  toDisplayList(showExtras: boolean): RawDisplayList;
  toStructuredText(options?: string): RawStructuredText;
  run(device: RawDevice, matrix: Float32Array, showExtras: boolean): void;
  getLinksJson(): string;
  searchJson(needle: string): string;
  asPDF(): RawPDFPage;
}

export interface RawDocument extends RawWasmHandle {
  needsPassword(): boolean;
  authenticatePassword(password: string): boolean;
  countPages(): number;
  loadPage(index: number): RawPage;
  isReflowable(): boolean;
  layout(width: number, height: number, em: number): void;
  getMetaData(key: string): string | undefined;
  isPDF(): boolean;
  asPDF(): RawPDFDocument;
  hasPermission(permission: string): boolean;
  loadOutlineJson(): string;
  outlineIterator(): RawOutlineIterator;
  getPageLabel(pageIndex: number): string | undefined;
  searchAllJson(needle: string, ignoreCase: boolean, wholeWords: boolean): string;
  takeWarningsJson(): string;
  compareJson(other: RawDocument, dpi: number): string;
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
  asNumber(): number;
  asString(): string;
  size(): number;
  get(key: string): RawPDFObject;
  getIndex(index: number): RawPDFObject;
  put(key: string, value: RawPDFObject): void;
  push(value: RawPDFObject): void;
  readStream(raw: boolean): Uint8Array;
}

export interface RawPDFGraftMap extends RawWasmHandle {
  graftPage(dst: RawPDFDocument, dstAt: number, srcPage: number): void;
}

export interface RawPDFAnnotation extends RawWasmHandle {
  infoJson(): string;
  isWidget(): boolean;
  asWidget(): RawPDFWidget;
  setContents(contents: string): void;
  setRect(rect: Float32Array): void;
  setFlags(flags: number): void;
  setOpacity(opacity: number): void;
  setColor(color: Float32Array): void;
  setBorderWidth(width: number): void;
}

export interface RawPDFWidget extends RawWasmHandle {
  infoJson(): string;
  setValue(value: string): void;
  toggle(): boolean;
}

export interface RawPDFPage extends RawWasmHandle {
  asPage(): RawPage;
  getBounds(): Float32Array;
  toPixmap(matrix: Float32Array, cs: RawColorSpace, alpha: boolean, showExtras: boolean): RawPixmap;
  toStructuredText(options?: string): RawStructuredText;
  countAnnotations(): number;
  getAnnotation(index: number): RawPDFAnnotation;
  createAnnotation(subtype: string, rect: Float32Array): RawPDFAnnotation;
  deleteAnnotation(annot: RawPDFAnnotation): void;
}

export interface RawPDFDocument extends RawWasmHandle {
  asDocument(): RawDocument;
  countPages(): number;
  loadPage(index: number): RawPDFPage;
  countObjects(): number;
  getTrailer(): RawPDFObject;
  getRoot(): RawPDFObject;
  insertPage(at: number, width: number, height: number, rotate: number): RawPDFObject;
  deletePage(at: number): void;
  rearrangePages(order: Uint32Array): void;
  saveToBuffer(options?: string): Uint8Array;
  newNull(): RawPDFObject;
  newBoolean(v: boolean): RawPDFObject;
  newInteger(v: number): RawPDFObject;
  newReal(v: number): RawPDFObject;
  newString(v: string): RawPDFObject;
  newName(v: string): RawPDFObject;
  newArray(): RawPDFObject;
  newDictionary(): RawPDFObject;
  addObject(obj: RawPDFObject): RawPDFObject;
  addStream(data: Uint8Array, dict: RawPDFObject): RawPDFObject;
  newGraftMap(): RawPDFGraftMap;
  canUndo(): boolean;
  canRedo(): boolean;
  undo(): boolean;
  redo(): boolean;
  hasUnsavedChanges(): boolean;
  bake(bakeAnnots: boolean, bakeWidgets: boolean): void;
  applyRedactions(blackBoxes: boolean): void;
  processContents(mode: number): void;
  exportXfdf(): string;
  importXfdf(xml: string): void;
  attachFile(
    filename: string,
    description: string | undefined,
    mimeType: string | undefined,
    relationship: string | undefined,
    data: Uint8Array,
  ): void;
  validateJson(pdfa?: string, pdfua?: string): string;
}

export interface RawStory extends RawWasmHandle {
  place(where: Float32Array): Float32Array;
  placeFitted(where: Float32Array, fitMode: number, least: number, most: number): Float32Array;
  draw(device: RawDevice, matrix: Float32Array): void;
  advance(): boolean;
  reset(): void;
  appendBodyElement(tag: string, text?: string, styleProp?: string, styleVal?: string): void;
}

export interface RawOcrEngine extends RawWasmHandle {
  recognizePixmapJson(pixmap: RawPixmap, language?: string): string;
}
