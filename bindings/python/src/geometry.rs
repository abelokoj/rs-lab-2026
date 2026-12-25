//! 2D geometry value types: `Point`, `Rect`, `IRect`, `Quad`, and `Matrix`.

use pyo3::exceptions::{PyIndexError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use rupdf_core::{IntRect, Matrix, Point, Quad, Rect};

/// A 2D point `(x, y)` in points or pixels.
#[pyclass(name = "Point", eq)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PyPoint {
    pub(crate) inner: Point,
}

impl From<Point> for PyPoint {
    fn from(inner: Point) -> Self {
        Self { inner }
    }
}

impl From<PyPoint> for Point {
    fn from(p: PyPoint) -> Self {
        p.inner
    }
}

#[pymethods]
impl PyPoint {
    #[new]
    #[pyo3(signature = (x = 0.0, y = 0.0))]
    const fn new(x: f32, y: f32) -> Self {
        Self {
            inner: Point::new(x, y),
        }
    }

    #[getter]
    const fn x(&self) -> f32 {
        self.inner.x
    }

    #[setter]
    fn set_x(&mut self, value: f32) {
        self.inner.x = value;
    }

    #[getter]
    const fn y(&self) -> f32 {
        self.inner.y
    }

    #[setter]
    fn set_y(&mut self, value: f32) {
        self.inner.y = value;
    }

    /// Returns this point transformed by `matrix`.
    #[must_use]
    fn transform(&self, matrix: &PyMatrix) -> Self {
        Self {
            inner: matrix.inner.transform_point(self.inner),
        }
    }

    /// Euclidean distance to `other`.
    #[must_use]
    fn distance_to(&self, other: &Self) -> f32 {
        (self.inner.x - other.inner.x).hypot(self.inner.y - other.inner.y)
    }

    fn __add__(&self, other: &Self) -> Self {
        Self::new(self.inner.x + other.inner.x, self.inner.y + other.inner.y)
    }

    fn __sub__(&self, other: &Self) -> Self {
        Self::new(self.inner.x - other.inner.x, self.inner.y - other.inner.y)
    }

    fn __mul__(&self, other: &Bound<'_, PyAny>) -> PyResult<Self> {
        if let Ok(matrix) = other.extract::<PyRef<'_, PyMatrix>>() {
            return Ok(self.transform(&matrix));
        }
        if let Ok(scalar) = other.extract::<f32>() {
            return Ok(Self::new(self.inner.x * scalar, self.inner.y * scalar));
        }
        Err(PyTypeError::new_err(
            "Point can only be multiplied by a Matrix or float",
        ))
    }

    const fn __len__(&self) -> usize {
        2
    }

    fn __getitem__(&self, index: isize) -> PyResult<f32> {
        match index {
            0 | -2 => Ok(self.inner.x),
            1 | -1 => Ok(self.inner.y),
            _ => Err(PyIndexError::new_err("Point index out of range")),
        }
    }

    fn __repr__(&self) -> String {
        format!("Point({}, {})", self.inner.x, self.inner.y)
    }
}

/// An axis-aligned floating-point bounding rectangle `(x0, y0, x1, y1)`.
#[pyclass(name = "Rect", eq)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PyRect {
    pub(crate) inner: Rect,
}

impl From<Rect> for PyRect {
    fn from(inner: Rect) -> Self {
        Self { inner }
    }
}

impl From<PyRect> for Rect {
    fn from(r: PyRect) -> Self {
        r.inner
    }
}

#[pymethods]
impl PyRect {
    #[new]
    #[pyo3(signature = (x0 = 0.0, y0 = 0.0, x1 = 0.0, y1 = 0.0))]
    fn new(x0: f32, y0: f32, x1: f32, y1: f32) -> Self {
        Self {
            inner: Rect::new(x0, y0, x1, y1),
        }
    }

    /// Returns the infinite rectangle covering the whole plane.
    #[staticmethod]
    const fn infinite() -> Self {
        Self {
            inner: Rect::INFINITE,
        }
    }

    /// Returns an invalid empty accumulator rectangle.
    #[staticmethod]
    const fn invalid() -> Self {
        Self {
            inner: Rect::INVALID,
        }
    }

    #[getter]
    const fn x0(&self) -> f32 {
        self.inner.x0
    }

    #[getter]
    const fn y0(&self) -> f32 {
        self.inner.y0
    }

    #[getter]
    const fn x1(&self) -> f32 {
        self.inner.x1
    }

    #[getter]
    const fn y1(&self) -> f32 {
        self.inner.y1
    }

    #[getter]
    fn width(&self) -> f32 {
        self.inner.width()
    }

    #[getter]
    fn height(&self) -> f32 {
        self.inner.height()
    }

    #[getter]
    fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    #[getter]
    fn is_valid(&self) -> bool {
        self.inner.is_valid()
    }

    #[getter]
    fn is_infinite(&self) -> bool {
        self.inner.is_infinite()
    }

    #[getter]
    const fn top_left(&self) -> PyPoint {
        PyPoint::new(self.inner.x0, self.inner.y0)
    }

    #[getter]
    const fn bottom_right(&self) -> PyPoint {
        PyPoint::new(self.inner.x1, self.inner.y1)
    }

    #[getter]
    const fn quad(&self) -> PyQuad {
        PyQuad {
            inner: Quad::from_rect(self.inner),
        }
    }

    #[getter]
    fn irect(&self) -> PyIRect {
        PyIRect {
            inner: self.inner.round_out(),
        }
    }

    /// Returns the smallest rectangle enclosing both `self` and `other`.
    #[must_use]
    fn union(&self, other: &Self) -> Self {
        Self {
            inner: self.inner.union(other.inner),
        }
    }

    /// Returns the intersection of `self` and `other`.
    #[must_use]
    fn intersect(&self, other: &Self) -> Self {
        Self {
            inner: self.inner.intersect(other.inner),
        }
    }

    /// Moves edges inward by `(dx, dy)` (negative values expand).
    #[must_use]
    fn inset(&self, dx: f32, dy: f32) -> Self {
        Self {
            inner: self.inner.inset(dx, dy),
        }
    }

    /// Shifts this rectangle by `(dx, dy)`.
    #[must_use]
    fn translate(&self, dx: f32, dy: f32) -> Self {
        Self {
            inner: self.inner.translate(dx, dy),
        }
    }

    /// Returns the tight axis-aligned bounds of this rectangle transformed by `matrix`.
    #[must_use]
    fn transform(&self, matrix: &PyMatrix) -> Self {
        Self {
            inner: matrix.inner.transform_rect(self.inner),
        }
    }

    /// Rounds outward to an integer pixel rectangle [`PyIRect`].
    #[must_use]
    fn round_out(&self) -> PyIRect {
        PyIRect {
            inner: self.inner.round_out(),
        }
    }

    /// Returns `True` if `point` or `rect` lies inside `self`.
    fn contains(&self, other: &Bound<'_, PyAny>) -> PyResult<bool> {
        if let Ok(pt) = other.extract::<PyRef<'_, PyPoint>>() {
            return Ok(self.inner.contains(pt.inner));
        }
        if let Ok(rect) = other.extract::<PyRef<'_, PyRect>>() {
            return Ok(self.inner.contains_rect(rect.inner));
        }
        Err(PyTypeError::new_err(
            "Rect.contains expects a Point or Rect",
        ))
    }

    fn __contains__(&self, other: &Bound<'_, PyAny>) -> PyResult<bool> {
        self.contains(other)
    }

    fn __or__(&self, other: &Self) -> Self {
        self.union(other)
    }

    fn __and__(&self, other: &Self) -> Self {
        self.intersect(other)
    }

    fn __mul__(&self, matrix: &PyMatrix) -> Self {
        self.transform(matrix)
    }

    fn __bool__(&self) -> bool {
        !self.inner.is_empty()
    }

    const fn __len__(&self) -> usize {
        4
    }

    fn __getitem__(&self, index: isize) -> PyResult<f32> {
        match index {
            0 | -4 => Ok(self.inner.x0),
            1 | -3 => Ok(self.inner.y0),
            2 | -2 => Ok(self.inner.x1),
            3 | -1 => Ok(self.inner.y1),
            _ => Err(PyIndexError::new_err("Rect index out of range")),
        }
    }

    fn __repr__(&self) -> String {
        format!(
            "Rect({}, {}, {}, {})",
            self.inner.x0, self.inner.y0, self.inner.x1, self.inner.y1
        )
    }
}

/// An integer pixel bounding rectangle `(x0, y0, x1, y1)`.
#[pyclass(name = "IRect", eq)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PyIRect {
    pub(crate) inner: IntRect,
}

impl From<IntRect> for PyIRect {
    fn from(inner: IntRect) -> Self {
        Self { inner }
    }
}

impl From<PyIRect> for IntRect {
    fn from(r: PyIRect) -> Self {
        r.inner
    }
}

#[pymethods]
impl PyIRect {
    #[new]
    #[pyo3(signature = (x0 = 0, y0 = 0, x1 = 0, y1 = 0))]
    fn new(x0: i32, y0: i32, x1: i32, y1: i32) -> Self {
        Self {
            inner: IntRect::new(x0, y0, x1, y1),
        }
    }

    #[getter]
    const fn x0(&self) -> i32 {
        self.inner.x0
    }

    #[getter]
    const fn y0(&self) -> i32 {
        self.inner.y0
    }

    #[getter]
    const fn x1(&self) -> i32 {
        self.inner.x1
    }

    #[getter]
    const fn y1(&self) -> i32 {
        self.inner.y1
    }

    #[getter]
    const fn width(&self) -> u32 {
        self.inner.width()
    }

    #[getter]
    const fn height(&self) -> u32 {
        self.inner.height()
    }

    #[getter]
    const fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    #[getter]
    fn is_infinite(&self) -> bool {
        self.inner.is_infinite()
    }

    #[getter]
    fn rect(&self) -> PyRect {
        PyRect {
            inner: Rect::from(self.inner),
        }
    }

    #[must_use]
    fn union(&self, other: &Self) -> Self {
        Self {
            inner: self.inner.union(other.inner),
        }
    }

    #[must_use]
    fn intersect(&self, other: &Self) -> Self {
        Self {
            inner: self.inner.intersect(other.inner),
        }
    }

    #[must_use]
    const fn translate(&self, dx: i32, dy: i32) -> Self {
        Self {
            inner: self.inner.translate(dx, dy),
        }
    }

    #[must_use]
    const fn contains_pixel(&self, x: i32, y: i32) -> bool {
        self.inner.contains(x, y)
    }

    fn __or__(&self, other: &Self) -> Self {
        self.union(other)
    }

    fn __and__(&self, other: &Self) -> Self {
        self.intersect(other)
    }

    const fn __bool__(&self) -> bool {
        !self.inner.is_empty()
    }

    const fn __len__(&self) -> usize {
        4
    }

    fn __getitem__(&self, index: isize) -> PyResult<i32> {
        match index {
            0 | -4 => Ok(self.inner.x0),
            1 | -3 => Ok(self.inner.y0),
            2 | -2 => Ok(self.inner.x1),
            3 | -1 => Ok(self.inner.y1),
            _ => Err(PyIndexError::new_err("IRect index out of range")),
        }
    }

    fn __repr__(&self) -> String {
        format!(
            "IRect({}, {}, {}, {})",
            self.inner.x0, self.inner.y0, self.inner.x1, self.inner.y1
        )
    }
}

/// An oriented four-corner quadrilateral `(ul, ur, ll, lr)`.
#[pyclass(name = "Quad", eq)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PyQuad {
    pub(crate) inner: Quad,
}

impl From<Quad> for PyQuad {
    fn from(inner: Quad) -> Self {
        Self { inner }
    }
}

impl From<PyQuad> for Quad {
    fn from(q: PyQuad) -> Self {
        q.inner
    }
}

#[pymethods]
impl PyQuad {
    #[new]
    fn new(ul: PyPoint, ur: PyPoint, ll: PyPoint, lr: PyPoint) -> Self {
        Self {
            inner: Quad {
                ul: ul.inner,
                ur: ur.inner,
                ll: ll.inner,
                lr: lr.inner,
            },
        }
    }

    /// Creates an axis-aligned [`PyQuad`] from a [`PyRect`].
    #[staticmethod]
    const fn from_rect(rect: &PyRect) -> Self {
        Self {
            inner: Quad::from_rect(rect.inner),
        }
    }

    #[getter]
    const fn ul(&self) -> PyPoint {
        PyPoint {
            inner: self.inner.ul,
        }
    }

    #[getter]
    const fn ur(&self) -> PyPoint {
        PyPoint {
            inner: self.inner.ur,
        }
    }

    #[getter]
    const fn ll(&self) -> PyPoint {
        PyPoint {
            inner: self.inner.ll,
        }
    }

    #[getter]
    const fn lr(&self) -> PyPoint {
        PyPoint {
            inner: self.inner.lr,
        }
    }

    #[getter]
    fn rect(&self) -> PyRect {
        PyRect {
            inner: self.inner.bounds(),
        }
    }

    #[getter]
    fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    #[must_use]
    fn contains(&self, point: &PyPoint) -> bool {
        self.inner.contains(point.inner)
    }

    #[must_use]
    fn translate(&self, dx: f32, dy: f32) -> Self {
        Self {
            inner: self.inner.translate(dx, dy),
        }
    }

    #[must_use]
    fn transform(&self, matrix: &PyMatrix) -> Self {
        Self {
            inner: matrix.inner.transform_quad(self.inner),
        }
    }

    fn __mul__(&self, matrix: &PyMatrix) -> Self {
        self.transform(matrix)
    }

    fn __repr__(&self) -> String {
        format!(
            "Quad(ul=({}, {}), ur=({}, {}), ll=({}, {}), lr=({}, {}))",
            self.inner.ul.x,
            self.inner.ul.y,
            self.inner.ur.x,
            self.inner.ur.y,
            self.inner.ll.x,
            self.inner.ll.y,
            self.inner.lr.x,
            self.inner.lr.y,
        )
    }
}

/// A 2D affine transformation matrix `[a b 0; c d 0; e f 1]`.
#[pyclass(name = "Matrix", eq)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PyMatrix {
    pub(crate) inner: Matrix,
}

impl From<Matrix> for PyMatrix {
    fn from(inner: Matrix) -> Self {
        Self { inner }
    }
}

impl From<PyMatrix> for Matrix {
    fn from(m: PyMatrix) -> Self {
        m.inner
    }
}

#[pymethods]
impl PyMatrix {
    #[new]
    #[pyo3(signature = (a = 1.0, b = 0.0, c = 0.0, d = 1.0, e = 0.0, f = 0.0))]
    const fn new(a: f32, b: f32, c: f32, d: f32, e: f32, f: f32) -> Self {
        Self {
            inner: Matrix::new(a, b, c, d, e, f),
        }
    }

    /// Returns the identity matrix.
    #[staticmethod]
    const fn identity() -> Self {
        Self {
            inner: Matrix::IDENTITY,
        }
    }

    /// Creates a scaling matrix `(sx, sy)`.
    #[staticmethod]
    #[pyo3(signature = (sx, sy = None))]
    fn scale(sx: f32, sy: Option<f32>) -> Self {
        Self {
            inner: Matrix::scale(sx, sy.unwrap_or(sx)),
        }
    }

    /// Creates a translation matrix `(tx, ty)`.
    #[staticmethod]
    const fn translate(tx: f32, ty: f32) -> Self {
        Self {
            inner: Matrix::translate(tx, ty),
        }
    }

    /// Creates a rotation matrix by `degrees`.
    #[staticmethod]
    fn rotate(degrees: f32) -> Self {
        Self {
            inner: Matrix::rotate(degrees),
        }
    }

    /// Creates a shear matrix `(sx, sy)`.
    #[staticmethod]
    const fn shear(sx: f32, sy: f32) -> Self {
        Self {
            inner: Matrix::shear(sx, sy),
        }
    }

    #[getter]
    const fn a(&self) -> f32 {
        self.inner.a
    }

    #[getter]
    const fn b(&self) -> f32 {
        self.inner.b
    }

    #[getter]
    const fn c(&self) -> f32 {
        self.inner.c
    }

    #[getter]
    const fn d(&self) -> f32 {
        self.inner.d
    }

    #[getter]
    const fn e(&self) -> f32 {
        self.inner.e
    }

    #[getter]
    const fn f(&self) -> f32 {
        self.inner.f
    }

    #[getter]
    fn is_rectilinear(&self) -> bool {
        self.inner.is_rectilinear()
    }

    #[getter]
    fn determinant(&self) -> f64 {
        self.inner.determinant()
    }

    #[getter]
    fn expansion(&self) -> f32 {
        self.inner.expansion()
    }

    /// Concatenates `self` followed by `other`.
    #[must_use]
    fn concat(&self, other: &Self) -> Self {
        Self {
            inner: self.inner.concat(other.inner),
        }
    }

    /// Returns the inverse matrix, or raises `ValueError` if singular.
    fn invert(&self) -> PyResult<Self> {
        self.inner
            .invert()
            .map(|inner| Self { inner })
            .ok_or_else(|| PyValueError::new_err("matrix is singular and cannot be inverted"))
    }

    /// Transforms a `Point`, `Rect`, or `Quad`.
    fn transform<'py>(
        &self,
        py: Python<'py>,
        target: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        if let Ok(pt) = target.extract::<PyRef<'_, PyPoint>>() {
            return Py::new(py, pt.transform(self)).map(|obj| obj.into_bound(py).into_any());
        }
        if let Ok(rect) = target.extract::<PyRef<'_, PyRect>>() {
            return Py::new(py, rect.transform(self)).map(|obj| obj.into_bound(py).into_any());
        }
        if let Ok(quad) = target.extract::<PyRef<'_, PyQuad>>() {
            return Py::new(py, quad.transform(self)).map(|obj| obj.into_bound(py).into_any());
        }
        Err(PyTypeError::new_err(
            "Matrix.transform expects a Point, Rect, or Quad",
        ))
    }

    fn __mul__(&self, other: &Self) -> Self {
        self.concat(other)
    }

    fn __invert__(&self) -> PyResult<Self> {
        self.invert()
    }

    const fn __len__(&self) -> usize {
        6
    }

    fn __getitem__(&self, index: isize) -> PyResult<f32> {
        match index {
            0 | -6 => Ok(self.inner.a),
            1 | -5 => Ok(self.inner.b),
            2 | -4 => Ok(self.inner.c),
            3 | -3 => Ok(self.inner.d),
            4 | -2 => Ok(self.inner.e),
            5 | -1 => Ok(self.inner.f),
            _ => Err(PyIndexError::new_err("Matrix index out of range")),
        }
    }

    fn __repr__(&self) -> String {
        format!(
            "Matrix({}, {}, {}, {}, {}, {})",
            self.inner.a, self.inner.b, self.inner.c, self.inner.d, self.inner.e, self.inner.f
        )
    }
}
