//! Geometry, buffer, and colorspace JS host classes:
//! `Buffer`, `Matrix`, `Rect`, `Quad`, `ColorSpace`, and `DefaultColorSpaces`.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use rupdf_color::{ColorSpace, ColorSpaceKind, DefaultColorSpaces};
use rupdf_core::{Matrix, Point, Quad, Rect};
use rupdf_js::{Class, Object, Runtime, Scope, ScriptError, Value};

use crate::script::state::{
    SharedScriptState, arg, colorspace_from_name, matrix_to_js_array, quad_to_js_array,
    rect_to_js_array, set_fn, val_to_bytes, val_to_colorspace, val_to_f32, val_to_i32,
    val_to_matrix, val_to_point, val_to_quad, val_to_rect, val_to_string, val_to_usize,
};

/// Mutable byte buffer exposed to JS as `Buffer`.
#[derive(Debug, Clone)]
pub(crate) struct JsBuffer {
    data: Rc<RefCell<Vec<u8>>>,
}

impl JsBuffer {
    pub(crate) fn new(bytes: Vec<u8>) -> Self {
        Self {
            data: Rc::new(RefCell::new(bytes)),
        }
    }

    pub(crate) fn bytes(&self) -> Vec<u8> {
        self.data.borrow().clone()
    }

    pub(crate) fn len(&self) -> usize {
        self.data.borrow().len()
    }

    pub(crate) fn extend_from_slice(&self, bytes: &[u8]) {
        self.data.borrow_mut().extend_from_slice(bytes);
    }
}

/// 2D affine matrix exposed to JS as `Matrix`.
#[derive(Debug, Clone)]
pub(crate) struct JsMatrix(Cell<Matrix>);

impl JsMatrix {
    pub(crate) const fn new(m: Matrix) -> Self {
        Self(Cell::new(m))
    }

    pub(crate) fn get(&self) -> Matrix {
        self.0.get()
    }
}

/// Axis-aligned rectangle exposed to JS as `Rect`.
#[derive(Debug, Clone)]
pub(crate) struct JsRect(Cell<Rect>);

impl JsRect {
    pub(crate) const fn new(r: Rect) -> Self {
        Self(Cell::new(r))
    }

    pub(crate) fn get(&self) -> Rect {
        self.0.get()
    }
}

/// Four-corner quadrilateral exposed to JS as `Quad`.
#[derive(Debug, Clone)]
pub(crate) struct JsQuad(Cell<Quad>);

impl JsQuad {
    pub(crate) const fn new(q: Quad) -> Self {
        Self(Cell::new(q))
    }

    pub(crate) fn get(&self) -> Quad {
        self.0.get()
    }
}

/// Color space exposed to JS as `ColorSpace`.
#[derive(Debug, Clone)]
pub(crate) struct JsColorSpace(ColorSpace);

impl JsColorSpace {
    pub(crate) const fn new(cs: ColorSpace) -> Self {
        Self(cs)
    }

    pub(crate) const fn space(&self) -> &ColorSpace {
        &self.0
    }
}

/// Default color spaces table exposed to JS as `DefaultColorSpaces`.
#[derive(Debug, Clone)]
pub(crate) struct JsDefaultColorSpaces {
    pub(crate) inner: Rc<RefCell<DefaultColorSpaces>>,
}

impl JsDefaultColorSpaces {
    pub(crate) fn new(defaults: DefaultColorSpaces) -> Self {
        Self {
            inner: Rc::new(RefCell::new(defaults)),
        }
    }

    pub(crate) fn snapshot(&self) -> DefaultColorSpaces {
        self.inner.borrow().clone()
    }
}

/// Registers `Buffer`, `Matrix`, `Rect`, `Quad`, `ColorSpace`, and `DefaultColorSpaces` on `runtime`.
pub(crate) fn register(runtime: &mut Runtime, state: SharedScriptState) -> Result<(), ScriptError> {
    register_buffer(runtime, Rc::clone(&state))?;
    register_matrix(runtime)?;
    register_rect(runtime)?;
    register_quad(runtime)?;
    register_colorspace(runtime)?;
    register_default_colorspaces(runtime)?;
    Ok(())
}

fn register_buffer(runtime: &mut Runtime, state: SharedScriptState) -> Result<(), ScriptError> {
    let save_state = Rc::clone(&state);
    let class = Class::<JsBuffer>::new("Buffer")
        .constructor(1, |scope, args| {
            let bytes = if args.is_empty() {
                Vec::new()
            } else if let Some(n) = args[0].as_number() {
                let cap = (n.max(0.0) as usize).min(64 * 1024 * 1024);
                scope.charge(cap)?;
                Vec::with_capacity(cap)
            } else {
                let data = val_to_bytes(scope, &args[0])?;
                scope.charge(data.len())?;
                data
            };
            Ok(JsBuffer::new(bytes))
        })
        .property("length", |this, _| Ok(Value::Number(this.len() as f64)))
        .method("getLength", 0, |this, _, _| {
            Ok(Value::Number(this.len() as f64))
        })
        .method("at", 1, |this, scope, args| {
            let idx = val_to_usize(scope, arg(args, 0), 0)?;
            Ok(this
                .data
                .borrow()
                .get(idx)
                .map_or(Value::Undefined, |&b| Value::Number(f64::from(b))))
        })
        .method("readByte", 1, |this, scope, args| {
            let idx = val_to_usize(scope, arg(args, 0), 0)?;
            Ok(this
                .data
                .borrow()
                .get(idx)
                .map_or(Value::Number(-1.0), |&b| Value::Number(f64::from(b))))
        })
        .method("writeByte", 1, |this, scope, args| {
            let b = (val_to_f32(scope, arg(args, 0), 0.0)? as i64 & 0xFF) as u8;
            scope.charge(1)?;
            this.data.borrow_mut().push(b);
            Ok(Value::Undefined)
        })
        .method("write", 1, |this, scope, args| {
            for a in args {
                let bytes = val_to_bytes(scope, a)?;
                scope.charge(bytes.len())?;
                this.data.borrow_mut().extend_from_slice(&bytes);
            }
            Ok(Value::Undefined)
        })
        .method("append", 1, |this, scope, args| {
            for a in args {
                let bytes = val_to_bytes(scope, a)?;
                scope.charge(bytes.len())?;
                this.data.borrow_mut().extend_from_slice(&bytes);
            }
            Ok(Value::Undefined)
        })
        .method("writeBuffer", 1, |this, scope, args| {
            let bytes = val_to_bytes(scope, arg(args, 0))?;
            scope.charge(bytes.len())?;
            this.data.borrow_mut().extend_from_slice(&bytes);
            Ok(Value::Undefined)
        })
        .method("appendBuffer", 1, |this, scope, args| {
            let bytes = val_to_bytes(scope, arg(args, 0))?;
            scope.charge(bytes.len())?;
            this.data.borrow_mut().extend_from_slice(&bytes);
            Ok(Value::Undefined)
        })
        .method("writeLine", 1, |this, scope, args| {
            let mut out = Vec::new();
            for (i, a) in args.iter().enumerate() {
                if i > 0 {
                    out.push(b' ');
                }
                out.extend_from_slice(val_to_string(scope, a)?.as_bytes());
            }
            out.push(b'\n');
            scope.charge(out.len())?;
            this.data.borrow_mut().extend_from_slice(&out);
            Ok(Value::Undefined)
        })
        .method("appendLine", 1, |this, scope, args| {
            let mut out = Vec::new();
            for (i, a) in args.iter().enumerate() {
                if i > 0 {
                    out.push(b' ');
                }
                out.extend_from_slice(val_to_string(scope, a)?.as_bytes());
            }
            out.push(b'\n');
            scope.charge(out.len())?;
            this.data.borrow_mut().extend_from_slice(&out);
            Ok(Value::Undefined)
        })
        .method("asString", 0, |this, _, _| {
            Ok(Value::String(
                String::from_utf8_lossy(&this.data.borrow()).into_owned(),
            ))
        })
        .method("asUint8Array", 0, |this, scope, _| {
            let bytes = this.data.borrow();
            scope.charge(bytes.len().saturating_mul(8))?;
            Ok(Value::Array(
                bytes.iter().map(|&b| Value::Number(f64::from(b))).collect(),
            ))
        })
        .method("asBase64", 0, |this, _, _| {
            Ok(Value::String(encode_base64(&this.data.borrow())))
        })
        .method("save", 1, move |this, scope, args| {
            let path = val_to_string(scope, arg(args, 0))?;
            save_state.borrow().write_file(&path, &this.data.borrow())?;
            Ok(Value::Undefined)
        })
        .method("slice", 2, |this, scope, args| {
            let data = this.data.borrow();
            let start = val_to_usize(scope, arg(args, 0), 0)?.min(data.len());
            let end = val_to_usize(scope, arg(args, 1), data.len())?
                .max(start)
                .min(data.len());
            let sliced = data[start..end].to_vec();
            scope.charge(sliced.len())?;
            Ok(Value::Object(scope.create(JsBuffer::new(sliced))?))
        })
        .method("clear", 0, |this, _, _| {
            this.data.borrow_mut().clear();
            Ok(Value::Undefined)
        })
        .method("isEmpty", 0, |this, _, _| {
            Ok(Value::Bool(this.data.borrow().is_empty()))
        })
        .method("truncate", 1, |this, scope, args| {
            let new_len = val_to_usize(scope, arg(args, 0), 0)?;
            this.data.borrow_mut().truncate(new_len);
            Ok(Value::Undefined)
        })
        .method("writeUInt16", 1, |this, scope, args| {
            let n = (val_to_i32(scope, arg(args, 0), 0)? as u32 & 0xFFFF) as u16;
            scope.charge(2)?;
            this.data.borrow_mut().extend_from_slice(&n.to_be_bytes());
            Ok(Value::Undefined)
        })
        .method("writeInt32", 1, |this, scope, args| {
            let n = val_to_i32(scope, arg(args, 0), 0)?;
            scope.charge(4)?;
            this.data.borrow_mut().extend_from_slice(&n.to_be_bytes());
            Ok(Value::Undefined)
        })
        .method("readInt32", 1, |this, scope, args| {
            let idx = val_to_usize(scope, arg(args, 0), 0)?;
            let buf = this.data.borrow();
            let Some(bytes) = buf.get(idx..idx + 4) else {
                return Err(ScriptError::range_error("readInt32 out of bounds"));
            };
            let arr: [u8; 4] = [bytes[0], bytes[1], bytes[2], bytes[3]];
            Ok(Value::Number(f64::from(i32::from_be_bytes(arr))))
        })
        .method("clone", 0, |this, scope, _| {
            let bytes = this.bytes();
            scope.charge(bytes.len())?;
            Ok(Value::Object(scope.create(JsBuffer::new(bytes))?))
        })
        .method("toString", 0, |this, _, _| {
            Ok(Value::String(
                String::from_utf8_lossy(&this.data.borrow()).into_owned(),
            ))
        });

    runtime.register(&class)?;
    runtime.enter(|scope| {
        let global = scope.global();
        let Value::Object(ctor) = scope.get(&global, "Buffer")? else {
            return Ok(());
        };
        set_fn(scope, &ctor, "fromBase64", 1, |scope, args| {
            let text = val_to_string(scope, arg(args, 0))?;
            let decoded = decode_base64(text.as_bytes())
                .map_err(|err| ScriptError::error(format!("invalid base64: {err}")))?;
            scope.charge(decoded.len())?;
            Ok(Value::Object(scope.create(JsBuffer::new(decoded))?))
        })?;
        set_fn(scope, &ctor, "fromString", 1, |scope, args| {
            let text = val_to_string(scope, arg(args, 0))?;
            let bytes = text.into_bytes();
            scope.charge(bytes.len())?;
            Ok(Value::Object(scope.create(JsBuffer::new(bytes))?))
        })?;
        let read_state = Rc::clone(&state);
        set_fn(scope, &ctor, "readFile", 1, move |scope, args| {
            let path = val_to_string(scope, arg(args, 0))?;
            let bytes = read_state.borrow().read_file(&path)?;
            scope.charge(bytes.len())?;
            Ok(Value::Object(scope.create(JsBuffer::new(bytes))?))
        })?;
        Ok(())
    })
}

fn register_matrix(runtime: &mut Runtime) -> Result<(), ScriptError> {
    let class = Class::<JsMatrix>::new("Matrix")
        .constructor(6, |scope, args| {
            if args.is_empty() {
                return Ok(JsMatrix::new(Matrix::IDENTITY));
            }
            if args.len() == 1 {
                return Ok(JsMatrix::new(val_to_matrix(scope, &args[0])?));
            }
            Ok(JsMatrix::new(Matrix::new(
                val_to_f32(scope, arg(args, 0), 1.0)?,
                val_to_f32(scope, arg(args, 1), 0.0)?,
                val_to_f32(scope, arg(args, 2), 0.0)?,
                val_to_f32(scope, arg(args, 3), 1.0)?,
                val_to_f32(scope, arg(args, 4), 0.0)?,
                val_to_f32(scope, arg(args, 5), 0.0)?,
            )))
        })
        .property("a", |this, _| Ok(Value::Number(f64::from(this.get().a))))
        .property("b", |this, _| Ok(Value::Number(f64::from(this.get().b))))
        .property("c", |this, _| Ok(Value::Number(f64::from(this.get().c))))
        .property("d", |this, _| Ok(Value::Number(f64::from(this.get().d))))
        .property("e", |this, _| Ok(Value::Number(f64::from(this.get().e))))
        .property("f", |this, _| Ok(Value::Number(f64::from(this.get().f))))
        .property("0", |this, _| Ok(Value::Number(f64::from(this.get().a))))
        .property("1", |this, _| Ok(Value::Number(f64::from(this.get().b))))
        .property("2", |this, _| Ok(Value::Number(f64::from(this.get().c))))
        .property("3", |this, _| Ok(Value::Number(f64::from(this.get().d))))
        .property("4", |this, _| Ok(Value::Number(f64::from(this.get().e))))
        .property("5", |this, _| Ok(Value::Number(f64::from(this.get().f))))
        .property("length", |_, _| Ok(Value::Number(6.0)))
        .method("concat", 1, |this, scope, args| {
            let other = val_to_matrix(scope, arg(args, 0))?;
            Ok(Value::Object(
                scope.create(JsMatrix::new(this.get().concat(other)))?,
            ))
        })
        .method("scale", 2, |this, scope, args| {
            let sx = val_to_f32(scope, arg(args, 0), 1.0)?;
            let sy = val_to_f32(scope, arg(args, 1), sx)?;
            Ok(Value::Object(scope.create(JsMatrix::new(
                this.get().concat(Matrix::scale(sx, sy)),
            ))?))
        })
        .method("rotate", 1, |this, scope, args| {
            let deg = val_to_f32(scope, arg(args, 0), 0.0)?;
            Ok(Value::Object(scope.create(JsMatrix::new(
                this.get().concat(Matrix::rotate(deg)),
            ))?))
        })
        .method("translate", 2, |this, scope, args| {
            let tx = val_to_f32(scope, arg(args, 0), 0.0)?;
            let ty = val_to_f32(scope, arg(args, 1), 0.0)?;
            Ok(Value::Object(scope.create(JsMatrix::new(
                this.get().concat(Matrix::translate(tx, ty)),
            ))?))
        })
        .method("shear", 2, |this, scope, args| {
            let sx = val_to_f32(scope, arg(args, 0), 0.0)?;
            let sy = val_to_f32(scope, arg(args, 1), 0.0)?;
            Ok(Value::Object(scope.create(JsMatrix::new(
                this.get().concat(Matrix::shear(sx, sy)),
            ))?))
        })
        .method("invert", 0, |this, scope, _| {
            let inv = this.get().invert().unwrap_or(Matrix::IDENTITY);
            Ok(Value::Object(scope.create(JsMatrix::new(inv))?))
        })
        .method("transformPoint", 1, |this, scope, args| {
            let pt = val_to_point(scope, arg(args, 0))?;
            let out = this.get().transform_point(pt);
            Ok(Value::Array(vec![
                Value::Number(f64::from(out.x)),
                Value::Number(f64::from(out.y)),
            ]))
        })
        .method("transformRect", 1, |this, scope, args| {
            let r = val_to_rect(scope, arg(args, 0))?;
            Ok(rect_to_js_array(this.get().transform_rect(r)))
        })
        .method("transformQuad", 1, |this, scope, args| {
            let q = val_to_quad(scope, arg(args, 0))?;
            Ok(quad_to_js_array(this.get().transform_quad(q)))
        })
        .method("isRectilinear", 0, |this, _, _| {
            Ok(Value::Bool(this.get().is_rectilinear()))
        })
        .method("expansion", 0, |this, _, _| {
            Ok(Value::Number(f64::from(this.get().expansion())))
        })
        .method("toArray", 0, |this, _, _| {
            Ok(matrix_to_js_array(this.get()))
        })
        .method("toString", 0, |this, _, _| {
            let m = this.get();
            Ok(Value::String(format!(
                "[{} {} {} {} {} {}]",
                m.a, m.b, m.c, m.d, m.e, m.f
            )))
        });

    runtime.register(&class)?;
    runtime.enter(|scope| {
        let global = scope.global();
        let Value::Object(ctor) = scope.get(&global, "Matrix")? else {
            return Ok(());
        };
        scope.set(&ctor, "identity", &matrix_to_js_array(Matrix::IDENTITY))?;
        set_fn(scope, &ctor, "scale", 2, |scope, args| {
            let sx = val_to_f32(scope, arg(args, 0), 1.0)?;
            let sy = val_to_f32(scope, arg(args, 1), sx)?;
            Ok(matrix_to_js_array(Matrix::scale(sx, sy)))
        })?;
        set_fn(scope, &ctor, "rotate", 1, |scope, args| {
            let deg = val_to_f32(scope, arg(args, 0), 0.0)?;
            Ok(matrix_to_js_array(Matrix::rotate(deg)))
        })?;
        set_fn(scope, &ctor, "translate", 2, |scope, args| {
            let tx = val_to_f32(scope, arg(args, 0), 0.0)?;
            let ty = val_to_f32(scope, arg(args, 1), 0.0)?;
            Ok(matrix_to_js_array(Matrix::translate(tx, ty)))
        })?;
        set_fn(scope, &ctor, "shear", 2, |scope, args| {
            let sx = val_to_f32(scope, arg(args, 0), 0.0)?;
            let sy = val_to_f32(scope, arg(args, 1), 0.0)?;
            Ok(matrix_to_js_array(Matrix::shear(sx, sy)))
        })?;
        set_fn(scope, &ctor, "concat", 2, |scope, args| {
            let a = val_to_matrix(scope, arg(args, 0))?;
            let b = val_to_matrix(scope, arg(args, 1))?;
            Ok(matrix_to_js_array(a.concat(b)))
        })?;
        set_fn(scope, &ctor, "invert", 1, |scope, args| {
            let m = val_to_matrix(scope, arg(args, 0))?;
            Ok(matrix_to_js_array(m.invert().unwrap_or(Matrix::IDENTITY)))
        })?;
        set_fn(scope, &ctor, "transformPoint", 2, |scope, args| {
            let p = val_to_point(scope, arg(args, 0))?;
            let m = val_to_matrix(scope, arg(args, 1))?;
            let out = m.transform_point(p);
            Ok(Value::Array(vec![
                Value::Number(f64::from(out.x)),
                Value::Number(f64::from(out.y)),
            ]))
        })?;
        set_fn(scope, &ctor, "transformRect", 2, |scope, args| {
            let r = val_to_rect(scope, arg(args, 0))?;
            let m = val_to_matrix(scope, arg(args, 1))?;
            Ok(rect_to_js_array(m.transform_rect(r)))
        })?;
        set_fn(scope, &ctor, "transformQuad", 2, |scope, args| {
            let q = val_to_quad(scope, arg(args, 0))?;
            let m = val_to_matrix(scope, arg(args, 1))?;
            Ok(quad_to_js_array(m.transform_quad(q)))
        })?;
        Ok(())
    })
}

fn register_rect(runtime: &mut Runtime) -> Result<(), ScriptError> {
    let class = Class::<JsRect>::new("Rect")
        .constructor(4, |scope, args| {
            if args.is_empty() {
                return Ok(JsRect::new(Rect::default()));
            }
            if args.len() == 1 {
                return Ok(JsRect::new(val_to_rect(scope, &args[0])?));
            }
            Ok(JsRect::new(Rect::new(
                val_to_f32(scope, arg(args, 0), 0.0)?,
                val_to_f32(scope, arg(args, 1), 0.0)?,
                val_to_f32(scope, arg(args, 2), 0.0)?,
                val_to_f32(scope, arg(args, 3), 0.0)?,
            )))
        })
        .property("x0", |this, _| Ok(Value::Number(f64::from(this.get().x0))))
        .property("y0", |this, _| Ok(Value::Number(f64::from(this.get().y0))))
        .property("x1", |this, _| Ok(Value::Number(f64::from(this.get().x1))))
        .property("y1", |this, _| Ok(Value::Number(f64::from(this.get().y1))))
        .property("0", |this, _| Ok(Value::Number(f64::from(this.get().x0))))
        .property("1", |this, _| Ok(Value::Number(f64::from(this.get().y0))))
        .property("2", |this, _| Ok(Value::Number(f64::from(this.get().x1))))
        .property("3", |this, _| Ok(Value::Number(f64::from(this.get().y1))))
        .property("width", |this, _| {
            Ok(Value::Number(f64::from(this.get().width())))
        })
        .property("height", |this, _| {
            Ok(Value::Number(f64::from(this.get().height())))
        })
        .property("length", |_, _| Ok(Value::Number(4.0)))
        .method("isEmpty", 0, |this, _, _| {
            Ok(Value::Bool(this.get().is_empty()))
        })
        .method("isInfinite", 0, |this, _, _| {
            Ok(Value::Bool(this.get().is_infinite()))
        })
        .method("isValid", 0, |this, _, _| {
            Ok(Value::Bool(this.get().is_valid()))
        })
        .method("contains", 2, |this, scope, args| {
            let pt = if args.len() >= 2 {
                Point::new(
                    val_to_f32(scope, &args[0], 0.0)?,
                    val_to_f32(scope, &args[1], 0.0)?,
                )
            } else {
                val_to_point(scope, arg(args, 0))?
            };
            Ok(Value::Bool(this.get().contains(pt)))
        })
        .method("intersect", 1, |this, scope, args| {
            let other = val_to_rect(scope, arg(args, 0))?;
            Ok(rect_to_js_array(this.get().intersect(other)))
        })
        .method("union", 1, |this, scope, args| {
            let other = val_to_rect(scope, arg(args, 0))?;
            Ok(rect_to_js_array(this.get().enclose(other)))
        })
        .method("includePoint", 2, |this, scope, args| {
            let pt = if args.len() >= 2 {
                Point::new(
                    val_to_f32(scope, &args[0], 0.0)?,
                    val_to_f32(scope, &args[1], 0.0)?,
                )
            } else {
                val_to_point(scope, arg(args, 0))?
            };
            let next = this.get().enclose_point(pt);
            this.0.set(next);
            Ok(rect_to_js_array(next))
        })
        .method("transform", 1, |this, scope, args| {
            let m = val_to_matrix(scope, arg(args, 0))?;
            Ok(rect_to_js_array(m.transform_rect(this.get())))
        })
        .method("round", 0, |this, _, _| {
            let ir = this.get().round_out();
            Ok(Value::Array(vec![
                Value::Number(f64::from(ir.x0)),
                Value::Number(f64::from(ir.y0)),
                Value::Number(f64::from(ir.x1)),
                Value::Number(f64::from(ir.y1)),
            ]))
        })
        .method("toQuad", 0, |this, _, _| {
            Ok(quad_to_js_array(Quad::from_rect(this.get())))
        })
        .method("inflate", 2, |this, scope, args| {
            let dx = val_to_f32(scope, arg(args, 0), 0.0)?;
            let dy = val_to_f32(scope, arg(args, 1), dx)?;
            let r = this.get();
            Ok(rect_to_js_array(Rect::new(
                r.x0 - dx,
                r.y0 - dy,
                r.x1 + dx,
                r.y1 + dy,
            )))
        })
        .method("inset", 2, |this, scope, args| {
            let dx = val_to_f32(scope, arg(args, 0), 0.0)?;
            let dy = val_to_f32(scope, arg(args, 1), dx)?;
            let r = this.get();
            Ok(rect_to_js_array(Rect::new(
                r.x0 + dx,
                r.y0 + dy,
                r.x1 - dx,
                r.y1 - dy,
            )))
        })
        .method("translate", 2, |this, scope, args| {
            let dx = val_to_f32(scope, arg(args, 0), 0.0)?;
            let dy = val_to_f32(scope, arg(args, 1), 0.0)?;
            Ok(rect_to_js_array(this.get().translate(dx, dy)))
        })
        .method("overlaps", 1, |this, scope, args| {
            let other = val_to_rect(scope, arg(args, 0))?;
            Ok(Value::Bool(!this.get().intersect(other).is_empty()))
        })
        .method("containsRect", 1, |this, scope, args| {
            let other = val_to_rect(scope, arg(args, 0))?;
            let r = this.get();
            Ok(Value::Bool(
                !other.is_empty()
                    && other.x0 >= r.x0
                    && other.y0 >= r.y0
                    && other.x1 <= r.x1
                    && other.y1 <= r.y1,
            ))
        })
        .method("toArray", 0, |this, _, _| Ok(rect_to_js_array(this.get())))
        .method("toString", 0, |this, _, _| {
            let r = this.get();
            Ok(Value::String(format!(
                "[{} {} {} {}]",
                r.x0, r.y0, r.x1, r.y1
            )))
        });

    runtime.register(&class)?;
    runtime.enter(|scope| {
        let global = scope.global();
        let Value::Object(ctor) = scope.get(&global, "Rect")? else {
            return Ok(());
        };
        scope.set(&ctor, "empty", &rect_to_js_array(Rect::default()))?;
        scope.set(&ctor, "infinite", &rect_to_js_array(Rect::INFINITE))?;
        set_fn(scope, &ctor, "isEmpty", 1, |scope, args| {
            Ok(Value::Bool(val_to_rect(scope, arg(args, 0))?.is_empty()))
        })?;
        set_fn(scope, &ctor, "isInfinite", 1, |scope, args| {
            Ok(Value::Bool(val_to_rect(scope, arg(args, 0))?.is_infinite()))
        })?;
        set_fn(scope, &ctor, "union", 2, |scope, args| {
            let a = val_to_rect(scope, arg(args, 0))?;
            let b = val_to_rect(scope, arg(args, 1))?;
            Ok(rect_to_js_array(a.enclose(b)))
        })?;
        set_fn(scope, &ctor, "intersect", 2, |scope, args| {
            let a = val_to_rect(scope, arg(args, 0))?;
            let b = val_to_rect(scope, arg(args, 1))?;
            Ok(rect_to_js_array(a.intersect(b)))
        })?;
        set_fn(scope, &ctor, "transform", 2, |scope, args| {
            let r = val_to_rect(scope, arg(args, 0))?;
            let m = val_to_matrix(scope, arg(args, 1))?;
            Ok(rect_to_js_array(m.transform_rect(r)))
        })?;
        set_fn(scope, &ctor, "round", 1, |scope, args| {
            let ir = val_to_rect(scope, arg(args, 0))?.round_out();
            Ok(Value::Array(vec![
                Value::Number(f64::from(ir.x0)),
                Value::Number(f64::from(ir.y0)),
                Value::Number(f64::from(ir.x1)),
                Value::Number(f64::from(ir.y1)),
            ]))
        })?;
        Ok(())
    })
}

fn register_quad(runtime: &mut Runtime) -> Result<(), ScriptError> {
    let class = Class::<JsQuad>::new("Quad")
        .constructor(8, |scope, args| {
            if args.is_empty() {
                return Ok(JsQuad::new(Quad::from_rect(Rect::default())));
            }
            if args.len() == 1 {
                return Ok(JsQuad::new(val_to_quad(scope, &args[0])?));
            }
            Ok(JsQuad::new(Quad {
                ul: Point::new(
                    val_to_f32(scope, arg(args, 0), 0.0)?,
                    val_to_f32(scope, arg(args, 1), 0.0)?,
                ),
                ur: Point::new(
                    val_to_f32(scope, arg(args, 2), 0.0)?,
                    val_to_f32(scope, arg(args, 3), 0.0)?,
                ),
                ll: Point::new(
                    val_to_f32(scope, arg(args, 4), 0.0)?,
                    val_to_f32(scope, arg(args, 5), 0.0)?,
                ),
                lr: Point::new(
                    val_to_f32(scope, arg(args, 6), 0.0)?,
                    val_to_f32(scope, arg(args, 7), 0.0)?,
                ),
            }))
        })
        .property("ulx", |this, _| {
            Ok(Value::Number(f64::from(this.get().ul.x)))
        })
        .property("uly", |this, _| {
            Ok(Value::Number(f64::from(this.get().ul.y)))
        })
        .property("urx", |this, _| {
            Ok(Value::Number(f64::from(this.get().ur.x)))
        })
        .property("ury", |this, _| {
            Ok(Value::Number(f64::from(this.get().ur.y)))
        })
        .property("llx", |this, _| {
            Ok(Value::Number(f64::from(this.get().ll.x)))
        })
        .property("lly", |this, _| {
            Ok(Value::Number(f64::from(this.get().ll.y)))
        })
        .property("lrx", |this, _| {
            Ok(Value::Number(f64::from(this.get().lr.x)))
        })
        .property("lry", |this, _| {
            Ok(Value::Number(f64::from(this.get().lr.y)))
        })
        .property("length", |_, _| Ok(Value::Number(8.0)))
        .method("toRect", 0, |this, _, _| {
            Ok(rect_to_js_array(this.get().bounds()))
        })
        .method("transform", 1, |this, scope, args| {
            let m = val_to_matrix(scope, arg(args, 0))?;
            Ok(quad_to_js_array(m.transform_quad(this.get())))
        })
        .method("contains", 2, |this, scope, args| {
            let pt = if args.len() >= 2 {
                Point::new(
                    val_to_f32(scope, &args[0], 0.0)?,
                    val_to_f32(scope, &args[1], 0.0)?,
                )
            } else {
                val_to_point(scope, arg(args, 0))?
            };
            Ok(Value::Bool(this.get().contains(pt)))
        })
        .method("toArray", 0, |this, _, _| Ok(quad_to_js_array(this.get())))
        .method("toString", 0, |this, _, _| {
            let q = this.get();
            Ok(Value::String(format!(
                "[{} {} {} {} {} {} {} {}]",
                q.ul.x, q.ul.y, q.ur.x, q.ur.y, q.ll.x, q.ll.y, q.lr.x, q.lr.y
            )))
        });

    runtime.register(&class)?;
    runtime.enter(|scope| {
        let global = scope.global();
        let Value::Object(ctor) = scope.get(&global, "Quad")? else {
            return Ok(());
        };
        set_fn(scope, &ctor, "fromRect", 1, |scope, args| {
            Ok(quad_to_js_array(Quad::from_rect(val_to_rect(
                scope,
                arg(args, 0),
            )?)))
        })?;
        set_fn(scope, &ctor, "toRect", 1, |scope, args| {
            Ok(rect_to_js_array(val_to_quad(scope, arg(args, 0))?.bounds()))
        })?;
        set_fn(scope, &ctor, "transform", 2, |scope, args| {
            let q = val_to_quad(scope, arg(args, 0))?;
            let m = val_to_matrix(scope, arg(args, 1))?;
            Ok(quad_to_js_array(m.transform_quad(q)))
        })?;
        Ok(())
    })
}

fn register_colorspace(runtime: &mut Runtime) -> Result<(), ScriptError> {
    let class = Class::<JsColorSpace>::new("ColorSpace")
        .constructor(1, |scope, args| {
            let name = val_to_string(scope, arg(args, 0))?;
            if name.is_empty() {
                Ok(JsColorSpace::new(ColorSpace::device_rgb()))
            } else {
                Ok(JsColorSpace::new(colorspace_from_name(&name)?))
            }
        })
        .method("getName", 0, |this, _, _| {
            Ok(Value::String(colorspace_name(this.space()).to_owned()))
        })
        .method("getNumberOfComponents", 0, |this, _, _| {
            Ok(Value::Number(this.space().components() as f64))
        })
        .method("getType", 0, |this, _, _| {
            Ok(Value::String(colorspace_name(this.space()).to_owned()))
        })
        .method("isGray", 0, |this, _, _| {
            Ok(Value::Bool(this.space().kind() == ColorSpaceKind::Gray))
        })
        .method("isRGB", 0, |this, _, _| {
            Ok(Value::Bool(matches!(
                this.space().kind(),
                ColorSpaceKind::Rgb | ColorSpaceKind::Bgr
            )))
        })
        .method("isCMYK", 0, |this, _, _| {
            Ok(Value::Bool(this.space().kind() == ColorSpaceKind::Cmyk))
        })
        .method("isLab", 0, |this, _, _| {
            Ok(Value::Bool(this.space().kind() == ColorSpaceKind::Lab))
        })
        .method("isSubtractive", 0, |this, _, _| {
            Ok(Value::Bool(matches!(
                this.space().kind(),
                ColorSpaceKind::Cmyk | ColorSpaceKind::Separation | ColorSpaceKind::DeviceN
            )))
        })
        .method("isIndexed", 0, |this, _, _| {
            Ok(Value::Bool(this.space().kind() == ColorSpaceKind::Indexed))
        })
        .method("isSeparation", 0, |this, _, _| {
            Ok(Value::Bool(
                this.space().kind() == ColorSpaceKind::Separation,
            ))
        })
        .method("isDeviceN", 0, |this, _, _| {
            Ok(Value::Bool(this.space().kind() == ColorSpaceKind::DeviceN))
        })
        .method("isICC", 0, |this, _, _| {
            Ok(Value::Bool(this.space().kind() == ColorSpaceKind::Icc))
        })
        .method("getDefaultColor", 0, |this, _, _| {
            let n = this.space().components();
            Ok(Value::Array(vec![Value::Number(0.0); n]))
        })
        .method("toString", 0, |this, _, _| {
            Ok(Value::String(colorspace_name(this.space()).to_owned()))
        });

    runtime.register(&class)?;
    runtime.enter(|scope| {
        let global = scope.global();
        let Value::Object(ctor) = scope.get(&global, "ColorSpace")? else {
            return Ok(());
        };
        attach_cs_const(scope, &ctor, "DeviceGray", ColorSpace::device_gray())?;
        attach_cs_const(scope, &ctor, "DeviceRGB", ColorSpace::device_rgb())?;
        attach_cs_const(scope, &ctor, "DeviceBGR", ColorSpace::device_bgr())?;
        attach_cs_const(scope, &ctor, "DeviceCMYK", ColorSpace::device_cmyk())?;
        attach_cs_const(
            scope,
            &ctor,
            "DeviceLab",
            ColorSpace::lab(
                [0.95047, 1.0, 1.08883],
                [0.0, 0.0, 0.0],
                [-100.0, 100.0, -100.0, 100.0],
            ),
        )?;
        set_fn(scope, &ctor, "fromName", 1, |scope, args| {
            let cs = colorspace_from_name(&val_to_string(scope, arg(args, 0))?)?;
            Ok(Value::Object(scope.create(JsColorSpace::new(cs))?))
        })?;
        Ok(())
    })
}

fn register_default_colorspaces(runtime: &mut Runtime) -> Result<(), ScriptError> {
    let class = Class::<JsDefaultColorSpaces>::new("DefaultColorSpaces")
        .constructor(0, |_, _| {
            Ok(JsDefaultColorSpaces::new(DefaultColorSpaces {
                gray: Some(ColorSpace::device_gray()),
                rgb: Some(ColorSpace::device_rgb()),
                cmyk: Some(ColorSpace::device_cmyk()),
                output_intent: None,
            }))
        })
        .method("getDefaultGray", 0, |this, scope, _| {
            let cs = this
                .inner
                .borrow()
                .gray
                .clone()
                .unwrap_or_else(ColorSpace::device_gray);
            Ok(Value::Object(scope.create(JsColorSpace::new(cs))?))
        })
        .method("setDefaultGray", 1, |this, scope, args| {
            let first = arg(args, 0);
            if first.is_nullish() {
                this.inner.borrow_mut().gray = None;
                return Ok(Value::Undefined);
            }
            let cs = val_to_colorspace(scope, first)?;
            if cs.components() != 1 {
                return Err(ScriptError::type_error(
                    "setDefaultGray requires a 1-component color space",
                ));
            }
            this.inner.borrow_mut().gray = Some(cs);
            Ok(Value::Undefined)
        })
        .method("getDefaultRGB", 0, |this, scope, _| {
            let cs = this
                .inner
                .borrow()
                .rgb
                .clone()
                .unwrap_or_else(ColorSpace::device_rgb);
            Ok(Value::Object(scope.create(JsColorSpace::new(cs))?))
        })
        .method("setDefaultRGB", 1, |this, scope, args| {
            let first = arg(args, 0);
            if first.is_nullish() {
                this.inner.borrow_mut().rgb = None;
                return Ok(Value::Undefined);
            }
            let cs = val_to_colorspace(scope, first)?;
            if cs.components() != 3 {
                return Err(ScriptError::type_error(
                    "setDefaultRGB requires a 3-component color space",
                ));
            }
            this.inner.borrow_mut().rgb = Some(cs);
            Ok(Value::Undefined)
        })
        .method("getDefaultCMYK", 0, |this, scope, _| {
            let cs = this
                .inner
                .borrow()
                .cmyk
                .clone()
                .unwrap_or_else(ColorSpace::device_cmyk);
            Ok(Value::Object(scope.create(JsColorSpace::new(cs))?))
        })
        .method("setDefaultCMYK", 1, |this, scope, args| {
            let first = arg(args, 0);
            if first.is_nullish() {
                this.inner.borrow_mut().cmyk = None;
                return Ok(Value::Undefined);
            }
            let cs = val_to_colorspace(scope, first)?;
            if cs.components() != 4 {
                return Err(ScriptError::type_error(
                    "setDefaultCMYK requires a 4-component color space",
                ));
            }
            this.inner.borrow_mut().cmyk = Some(cs);
            Ok(Value::Undefined)
        })
        .method("getOutputIntent", 0, |this, scope, _| {
            match this.inner.borrow().output_intent.clone() {
                Some(cs) => Ok(Value::Object(scope.create(JsColorSpace::new(cs))?)),
                None => Ok(Value::Null),
            }
        })
        .method("setOutputIntent", 1, |this, scope, args| {
            let first = arg(args, 0);
            if first.is_nullish() {
                this.inner.borrow_mut().output_intent = None;
                return Ok(Value::Undefined);
            }
            let cs = val_to_colorspace(scope, first)?;
            this.inner.borrow_mut().output_intent = Some(cs);
            Ok(Value::Undefined)
        })
        .method("clone", 0, |this, scope, _| {
            Ok(Value::Object(
                scope.create(JsDefaultColorSpaces::new(this.snapshot()))?,
            ))
        })
        .method("toString", 0, |_, _, _| {
            Ok(Value::String("[object DefaultColorSpaces]".to_owned()))
        });

    runtime.register(&class)
}

fn attach_cs_const(
    scope: &mut Scope<'_>,
    ctor: &Object,
    name: &str,
    space: ColorSpace,
) -> Result<(), ScriptError> {
    let obj = scope.create(JsColorSpace::new(space))?;
    scope.set(ctor, name, &Value::Object(obj))
}

pub(crate) fn colorspace_name(cs: &ColorSpace) -> &'static str {
    match cs.kind() {
        ColorSpaceKind::Gray => "DeviceGray",
        ColorSpaceKind::Rgb => "DeviceRGB",
        ColorSpaceKind::Bgr => "DeviceBGR",
        ColorSpaceKind::Cmyk => "DeviceCMYK",
        ColorSpaceKind::Lab => "DeviceLab",
        ColorSpaceKind::Indexed => "Indexed",
        ColorSpaceKind::Separation => "Separation",
        _ => "ICCBased",
    }
}

const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encodes `input` into standard RFC 4648 base64.
fn encode_base64(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(char::from(B64_ALPHABET[((triple >> 18) & 0x3F) as usize]));
        out.push(char::from(B64_ALPHABET[((triple >> 12) & 0x3F) as usize]));
        if chunk.len() > 1 {
            out.push(char::from(B64_ALPHABET[((triple >> 6) & 0x3F) as usize]));
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(char::from(B64_ALPHABET[(triple & 0x3F) as usize]));
        } else {
            out.push('=');
        }
    }
    out
}

/// Decodes standard RFC 4648 base64 (ignoring ASCII whitespace).
fn decode_base64(input: &[u8]) -> Result<Vec<u8>, &'static str> {
    let mut quad = [0_u8; 4];
    let mut qlen = 0_usize;
    let mut pad = 0_usize;
    let mut out = Vec::with_capacity(input.len() * 3 / 4);

    for &byte in input {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if byte == b'=' {
            pad += 1;
            quad[qlen] = 0;
            qlen += 1;
        } else {
            if pad > 0 {
                return Err("unexpected data after '=' padding");
            }
            let val = match byte {
                b'A'..=b'Z' => byte - b'A',
                b'a'..=b'z' => byte - b'a' + 26,
                b'0'..=b'9' => byte - b'0' + 52,
                b'+' | b'-' => 62,
                b'/' | b'_' => 63,
                _ => return Err("invalid base64 character"),
            };
            quad[qlen] = val;
            qlen += 1;
        }
        if qlen == 4 {
            let v = (u32::from(quad[0]) << 18)
                | (u32::from(quad[1]) << 12)
                | (u32::from(quad[2]) << 6)
                | u32::from(quad[3]);
            out.push(((v >> 16) & 0xFF) as u8);
            if pad < 2 {
                out.push(((v >> 8) & 0xFF) as u8);
            }
            if pad == 0 {
                out.push((v & 0xFF) as u8);
            }
            qlen = 0;
            pad = 0;
        }
    }
    if qlen != 0 {
        return Err("truncated base64 input");
    }
    Ok(out)
}
