//! PDF functions (ISO 32000-2, 7.10).

use std::sync::Arc;

use rupdf_color::TintTransform;
use rupdf_core::number::parse_real_lenient;
use rupdf_display::ColorFunction;

use super::ResourceError;
use super::loader::{Cached, Kind, Loaded, Scope, WRONG_KIND};
use crate::syntax::{Dict, Object, is_whitespace};

/// The most inputs, or outputs, of a function: as many as the colorants of a `DeviceN` space.
const MAX_ARITY: usize = 32;

/// Inputs of a sampled function that are interpolated at once with products of weights. With
/// more, the 2^n corners of a cell take too long, and a simplex of n + 1 corners is used.
const MAX_LINEAR_INPUTS: usize = 6;

/// As [`MAX_LINEAR_INPUTS`], for cubic interpolation with 4^n points.
const MAX_CUBIC_INPUTS: usize = 4;

/// The stack size the standard requires for calculator functions.
const STACK_SIZE: usize = 100;

/// Operators in one calculator function.
const MAX_OPERATORS: usize = 1 << 16;

/// Nested `if` and `ifelse` blocks in one calculator function.
const MAX_BLOCKS: usize = 64;

type Interval = [f32; 2];

/// A PDF function: a rule that turns some numbers into others.
#[derive(Debug)]
pub struct Function {
    inputs: usize,
    outputs: usize,
    domain: Box<[Interval]>,
    range: Box<[Interval]>,
    rule: Rule,
}

#[derive(Debug)]
enum Rule {
    Identity,
    Sampled(Sampled),
    Exponential {
        ends: Box<[Interval]>,
        exponent: f32,
    },
    Stitching {
        functions: Box<[Arc<Function>]>,
        bounds: Box<[f32]>,
        encode: Box<[Interval]>,
    },
    Calculator(Program),
    /// One function for each output.
    Array(Box<[Arc<Function>]>),
}

impl Function {
    /// Returns the number of inputs.
    #[must_use]
    pub const fn inputs(&self) -> usize {
        self.inputs
    }

    /// Returns the number of outputs.
    #[must_use]
    pub const fn outputs(&self) -> usize {
        self.outputs
    }

    /// Evaluates the function.
    ///
    /// Inputs outside the domain are moved to its edge, and missing inputs count as 0. All of
    /// `output` is written, always with finite numbers; elements past the last output become 0.
    pub fn eval(&self, input: &[f32], output: &mut [f32]) {
        output.fill(0.0);
        if matches!(self.rule, Rule::Identity) {
            for (out, value) in output.iter_mut().zip(input) {
                *out = if value.is_finite() { *value } else { 0.0 };
            }
            return;
        }
        let mut inputs = [0.0; MAX_ARITY];
        for (value, given) in inputs.iter_mut().zip(input) {
            *value = *given;
        }
        for (value, domain) in inputs.iter_mut().zip(&self.domain) {
            *value = clip(*value, *domain);
        }
        let inputs = &inputs[..self.inputs.min(MAX_ARITY)];
        let mut results = [0.0; MAX_ARITY];
        let results = &mut results[..self.outputs.min(MAX_ARITY)];
        self.apply(inputs, results);
        for (value, range) in results.iter_mut().zip(&self.range) {
            *value = clip(*value, *range);
        }
        for (out, value) in output.iter_mut().zip(results.iter()) {
            *out = if value.is_finite() { *value } else { 0.0 };
        }
    }

    fn apply(&self, inputs: &[f32], results: &mut [f32]) {
        let first = inputs.first().copied().unwrap_or(0.0);
        match &self.rule {
            Rule::Identity => {}
            Rule::Sampled(table) => table.eval(inputs, &self.domain, results),
            Rule::Exponential { ends, exponent } => {
                let position = if *exponent == 1.0 {
                    first
                } else {
                    first.powf(*exponent)
                };
                for (result, [start, end]) in results.iter_mut().zip(ends) {
                    *result = start + position * (end - start);
                }
            }
            Rule::Stitching {
                functions,
                bounds,
                encode,
            } => {
                let part = bounds
                    .iter()
                    .position(|bound| first < *bound)
                    .unwrap_or(bounds.len())
                    .min(functions.len().saturating_sub(1));
                let domain = self.domain.first().copied().unwrap_or([0.0, 1.0]);
                let start = match part.checked_sub(1) {
                    Some(before) => bounds.get(before).copied().unwrap_or(domain[0]),
                    None => domain[0],
                };
                let end = bounds.get(part).copied().unwrap_or(domain[1]);
                let encode = encode.get(part).copied().unwrap_or([0.0, 1.0]);
                if let Some(function) = functions.get(part) {
                    function.eval(&[interpolate(first, [start, end], encode)], results);
                }
            }
            Rule::Calculator(program) => program.run(inputs).write_top(results),
            Rule::Array(functions) => {
                for (function, result) in functions.iter().zip(results) {
                    function.eval(inputs, std::slice::from_mut(result));
                }
            }
        }
    }

    fn identity() -> Self {
        Self {
            inputs: 1,
            outputs: 1,
            domain: Box::default(),
            range: Box::default(),
            rule: Rule::Identity,
        }
    }

    /// The memory this function takes, without the functions inside it.
    fn cost(&self) -> usize {
        let own = match &self.rule {
            Rule::Sampled(table) => table.data.len(),
            Rule::Calculator(program) => size_of_val(&*program.operators),
            Rule::Stitching { bounds, .. } => bounds.len() * 32,
            _ => 0,
        };
        own + size_of::<Self>() + (self.inputs + self.outputs) * 16
    }
}

impl ColorFunction for Function {
    fn eval(&self, input: &[f32], output: &mut [f32]) {
        Self::eval(self, input, output);
    }
}

impl TintTransform for Function {
    fn eval(&self, input: &[f32], output: &mut [f32]) {
        Self::eval(self, input, output);
    }
}

/// Moves a value into an interval; what is not a number becomes the start.
fn clip(value: f32, [low, high]: Interval) -> f32 {
    value.max(low).min(high)
}

fn interpolate(value: f32, from: Interval, to: Interval) -> f32 {
    let length = from[1] - from[0];
    if length == 0.0 {
        return to[0];
    }
    to[0] + (value - from[0]) * (to[1] - to[0]) / length
}

/// A table of samples on a regular grid (type 0).
#[derive(Debug)]
struct Sampled {
    axes: Box<[Axis]>,
    decode: Box<[Interval]>,
    bits: usize,
    is_cubic: bool,
    data: Vec<u8>,
}

#[derive(Debug)]
struct Axis {
    /// Grid points along this input; at least 1.
    size: usize,
    /// Grid points between neighbors along this input.
    stride: usize,
    encode: Interval,
}

/// The grid points along one input that a result is made of.
#[derive(Clone, Copy, Default)]
struct Taps {
    offsets: [usize; 4],
    weights: [f32; 4],
}

/// Where an input lies between two grid points.
#[derive(Clone, Copy, Default)]
struct Between {
    axis: usize,
    cell: usize,
    fraction: f32,
}

impl Sampled {
    fn eval(&self, inputs: &[f32], domain: &[Interval], results: &mut [f32]) {
        let mut base = 0;
        let mut between = [Between::default(); MAX_ARITY];
        let mut active = 0;
        for (number, ((axis, value), domain)) in
            self.axes.iter().zip(inputs).zip(domain).enumerate()
        {
            let last = (axis.size - 1) as f32;
            let position = clip(interpolate(*value, *domain, axis.encode), [0.0, last]);
            let cell = (position as usize).min(axis.size - 1);
            let fraction = position - cell as f32;
            if fraction > 0.0 && cell + 1 < axis.size {
                between[active] = Between {
                    axis: number,
                    cell,
                    fraction,
                };
                active += 1;
            } else {
                base += cell * axis.stride;
            }
        }
        let between = &mut between[..active];
        if active > MAX_LINEAR_INPUTS {
            self.add_simplex(base, between, results);
        } else {
            self.add_product(base, between, results);
        }
        for (result, [low, high]) in results.iter_mut().zip(&self.decode) {
            *result = low + *result * (high - low);
        }
    }

    /// Adds up the grid points around the input, each weighted along every input.
    fn add_product(&self, base: usize, between: &[Between], results: &mut [f32]) {
        let is_cubic = self.is_cubic && between.len() <= MAX_CUBIC_INPUTS;
        let count = if is_cubic { 4 } else { 2 };
        let mut taps = [Taps::default(); MAX_LINEAR_INPUTS];
        for (tap, between) in taps.iter_mut().zip(between) {
            let axis = &self.axes[between.axis];
            *tap = if is_cubic {
                cubic_taps(between.cell, between.fraction, axis)
            } else {
                Taps {
                    offsets: [
                        between.cell * axis.stride,
                        (between.cell + 1) * axis.stride,
                        0,
                        0,
                    ],
                    weights: [1.0 - between.fraction, between.fraction, 0.0, 0.0],
                }
            };
        }
        let taps = &taps[..between.len()];
        let mut choice = [0_usize; MAX_LINEAR_INPUTS];
        loop {
            let mut point = base;
            let mut weight = 1.0;
            for (tap, choice) in taps.iter().zip(choice) {
                point += tap.offsets[choice];
                weight *= tap.weights[choice];
            }
            self.add_point(point, weight, results);
            // Counts through all choices like an odometer.
            let mut wheels = choice[..taps.len()].iter_mut();
            loop {
                let Some(wheel) = wheels.next() else {
                    return;
                };
                *wheel += 1;
                if *wheel < count {
                    break;
                }
                *wheel = 0;
            }
        }
    }

    /// Walks from the lowest corner of the cell to the highest, along the input with the largest
    /// fraction first. The corners passed are those of the simplex around the input.
    fn add_simplex(&self, base: usize, between: &mut [Between], results: &mut [f32]) {
        between.sort_by(|a, b| b.fraction.total_cmp(&a.fraction));
        let mut point = base;
        for step in between.iter() {
            point += step.cell * self.axes[step.axis].stride;
        }
        let mut before = 1.0;
        for step in between.iter() {
            self.add_point(point, before - step.fraction, results);
            point += self.axes[step.axis].stride;
            before = step.fraction;
        }
        self.add_point(point, before, results);
    }

    fn add_point(&self, point: usize, weight: f32, results: &mut [f32]) {
        if weight == 0.0 {
            return;
        }
        let first = point * self.decode.len();
        for (number, result) in results.iter_mut().enumerate() {
            *result += weight * self.sample(first + number);
        }
    }

    /// Returns a sample from 0 to 1. Samples past the end of the data are 0.
    fn sample(&self, index: usize) -> f32 {
        let bit = index * self.bits;
        let start = bit / 8;
        // A sample of 32 bits that starts inside a byte touches 5 bytes.
        let window = (0..5).fold(0_u64, |window, offset| {
            let byte = self.data.get(start + offset).copied().unwrap_or(0);
            (window << 8) | u64::from(byte)
        });
        let max = (1_u64 << self.bits) - 1;
        let value = (window >> (40 - self.bits - bit % 8)) & max;
        (value as f64 / max as f64) as f32
    }
}

/// Weights of a Catmull-Rom spline. A missing neighbor at the edge of the grid is replaced by the
/// straight line through the two points next to it, whose weights change accordingly.
fn cubic_taps(cell: usize, t: f32, axis: &Axis) -> Taps {
    let (square, cube) = (t * t, t * t * t);
    let mut weights = [
        0.5 * (2.0 * square - t - cube),
        0.5 * (2.0 - 5.0 * square + 3.0 * cube),
        0.5 * (t + 4.0 * square - 3.0 * cube),
        0.5 * (cube - square),
    ];
    let mut points = [cell, cell, cell + 1, cell + 1];
    if cell > 0 {
        points[0] = cell - 1;
    } else {
        weights[1] += 2.0 * weights[0];
        weights[2] -= weights[0];
        weights[0] = 0.0;
    }
    if cell + 2 < axis.size {
        points[3] = cell + 2;
    } else {
        weights[2] += 2.0 * weights[3];
        weights[1] -= weights[3];
        weights[3] = 0.0;
    }
    Taps {
        offsets: points.map(|point| point * axis.stride),
        weights,
    }
}

/// A value on the stack of a calculator function.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Value {
    Int(i32),
    Real(f64),
    Bool(bool),
}

impl Value {
    fn number(self) -> Option<f64> {
        match self {
            Self::Int(value) => Some(f64::from(value)),
            Self::Real(value) => Some(value),
            Self::Bool(_) => None,
        }
    }

    /// Returns an integer; a real number loses its fraction.
    fn int(self) -> Option<i32> {
        match self {
            Self::Int(value) => Some(value),
            Self::Real(value) => Some(value as i32),
            Self::Bool(_) => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Operator {
    Push(Value),
    /// Skips operators if the value on top of the stack is false.
    SkipUnless(usize),
    Skip(usize),
    Abs,
    Add,
    And,
    Atan,
    Bitshift,
    Ceiling,
    Copy,
    Cos,
    Cvi,
    Cvr,
    Div,
    Dup,
    Eq,
    Exch,
    Exp,
    Floor,
    Ge,
    Gt,
    Idiv,
    Index,
    Le,
    Ln,
    Log,
    Lt,
    Mod,
    Mul,
    Ne,
    Neg,
    Not,
    Or,
    Pop,
    Roll,
    Round,
    Sin,
    Sqrt,
    Sub,
    Truncate,
    Xor,
}

impl Operator {
    fn from_word(word: &[u8]) -> Option<Self> {
        Some(match word {
            b"abs" => Self::Abs,
            b"add" => Self::Add,
            b"and" => Self::And,
            b"atan" => Self::Atan,
            b"bitshift" => Self::Bitshift,
            b"ceiling" => Self::Ceiling,
            b"copy" => Self::Copy,
            b"cos" => Self::Cos,
            b"cvi" => Self::Cvi,
            b"cvr" => Self::Cvr,
            b"div" => Self::Div,
            b"dup" => Self::Dup,
            b"eq" => Self::Eq,
            b"exch" => Self::Exch,
            b"exp" => Self::Exp,
            b"false" => Self::Push(Value::Bool(false)),
            b"floor" => Self::Floor,
            b"ge" => Self::Ge,
            b"gt" => Self::Gt,
            b"idiv" => Self::Idiv,
            b"index" => Self::Index,
            b"le" => Self::Le,
            b"ln" => Self::Ln,
            b"log" => Self::Log,
            b"lt" => Self::Lt,
            b"mod" => Self::Mod,
            b"mul" => Self::Mul,
            b"ne" => Self::Ne,
            b"neg" => Self::Neg,
            b"not" => Self::Not,
            b"or" => Self::Or,
            b"pop" => Self::Pop,
            b"roll" => Self::Roll,
            b"round" => Self::Round,
            b"sin" => Self::Sin,
            b"sqrt" => Self::Sqrt,
            b"sub" => Self::Sub,
            b"true" => Self::Push(Value::Bool(true)),
            b"truncate" => Self::Truncate,
            b"xor" => Self::Xor,
            _ => return parse_number(word).map(Self::Push),
        })
    }
}

fn parse_number(word: &[u8]) -> Option<Value> {
    let text = std::str::from_utf8(word).ok()?;
    if let Ok(value) = text.parse::<i32>() {
        return Some(Value::Int(value));
    }
    // Reals may have an exponent here, unlike elsewhere in PDF. Words such as "inf" are no
    // numbers.
    if !word.iter().any(u8::is_ascii_digit) {
        return None;
    }
    let value = text.parse().ok().or_else(|| parse_real_lenient(word))?;
    Some(Value::Real(value))
}

/// A PostScript calculator function (type 4) without its braces.
#[derive(Debug)]
struct Program {
    operators: Box<[Operator]>,
}

/// An open brace of the source.
enum Block {
    /// The first block after a condition, with the position of its [`Operator::SkipUnless`].
    Then(usize),
    /// The second block, with the position of the [`Operator::Skip`] in front of it.
    Else(usize),
}

impl Program {
    fn compile(source: &[u8]) -> Result<Self, ResourceError> {
        const DAMAGED: ResourceError = ResourceError::Invalid("calculator function");
        let mut words = Words { rest: source };
        if words.next() != Some(&b"{"[..]) {
            return Err(DAMAGED);
        }
        let mut operators = Vec::new();
        let mut blocks = Vec::new();
        loop {
            if operators.len() >= MAX_OPERATORS {
                return Err(ResourceError::LimitExceeded("operators in a function"));
            }
            let Some(word) = words.next() else {
                if blocks.is_empty() {
                    // Only the last brace is missing.
                    break;
                }
                return Err(DAMAGED);
            };
            match word {
                b"{" => {
                    if blocks.len() >= MAX_BLOCKS {
                        return Err(ResourceError::LimitExceeded("blocks in a function"));
                    }
                    blocks.push(Block::Then(operators.len()));
                    operators.push(Operator::SkipUnless(0));
                }
                b"}" => match blocks.pop() {
                    None => break,
                    Some(Block::Then(start)) => match words.next() {
                        Some(b"if") => {
                            operators[start] = Operator::SkipUnless(operators.len() - start - 1);
                        }
                        Some(b"{") => {
                            blocks.push(Block::Else(operators.len()));
                            operators.push(Operator::Skip(0));
                            operators[start] = Operator::SkipUnless(operators.len() - start - 1);
                        }
                        _ => return Err(DAMAGED),
                    },
                    Some(Block::Else(start)) => {
                        if words.next() != Some(&b"ifelse"[..]) {
                            return Err(DAMAGED);
                        }
                        operators[start] = Operator::Skip(operators.len() - start - 1);
                    }
                },
                _ => operators.push(Operator::from_word(word).ok_or(DAMAGED)?),
            }
        }
        Ok(Self {
            operators: operators.into(),
        })
    }

    /// Runs the program. An operator that fails ends it early.
    fn run(&self, inputs: &[f32]) -> Stack {
        let mut stack = Stack::new();
        for input in inputs {
            if stack.push(Value::Real(f64::from(*input))).is_none() {
                return stack;
            }
        }
        // All skips go forward, so every operator runs at most once.
        let mut next = 0;
        while let Some(operator) = self.operators.get(next) {
            next += 1;
            let skipped = match operator {
                Operator::Skip(count) => Some(*count),
                Operator::SkipUnless(count) => stack
                    .pop_bool()
                    .map(|condition| if condition { 0 } else { *count }),
                _ => stack.execute(*operator).map(|()| 0),
            };
            let Some(skipped) = skipped else {
                break;
            };
            next += skipped;
        }
        stack
    }
}

/// Splits the source of a calculator function at white space and braces.
struct Words<'a> {
    rest: &'a [u8],
}

impl<'a> Iterator for Words<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        loop {
            let first = *self.rest.first()?;
            let len = match first {
                b'%' => {
                    let end = |byte: &u8| matches!(byte, b'\r' | b'\n');
                    let len = self.rest.iter().position(end);
                    self.rest = &self.rest[len.unwrap_or(self.rest.len())..];
                    continue;
                }
                b'{' | b'}' => 1,
                _ if is_whitespace(first) => {
                    self.rest = &self.rest[1..];
                    continue;
                }
                _ => {
                    let end =
                        |byte: &u8| is_whitespace(*byte) || matches!(byte, b'{' | b'}' | b'%');
                    self.rest.iter().position(end).unwrap_or(self.rest.len())
                }
            };
            let (word, rest) = self.rest.split_at(len);
            self.rest = rest;
            return Some(word);
        }
    }
}

struct Stack {
    values: [Value; STACK_SIZE],
    len: usize,
}

impl Stack {
    const fn new() -> Self {
        Self {
            values: [Value::Int(0); STACK_SIZE],
            len: 0,
        }
    }

    fn used(&self) -> &[Value] {
        &self.values[..self.len]
    }

    fn push(&mut self, value: Value) -> Option<()> {
        *self.values.get_mut(self.len)? = value;
        self.len += 1;
        Some(())
    }

    fn pop(&mut self) -> Option<Value> {
        self.len = self.len.checked_sub(1)?;
        Some(self.values[self.len])
    }

    fn pop_bool(&mut self) -> Option<bool> {
        match self.pop()? {
            Value::Bool(value) => Some(value),
            // Some producers use numbers as conditions.
            Value::Int(value) => Some(value != 0),
            Value::Real(value) => Some(value != 0.0),
        }
    }

    fn pop_number(&mut self) -> Option<f64> {
        self.pop()?.number()
    }

    fn pop_int(&mut self) -> Option<i32> {
        self.pop()?.int()
    }

    fn pop_count(&mut self) -> Option<usize> {
        usize::try_from(self.pop_int()?).ok()
    }

    fn real(&mut self, rule: impl Fn(f64) -> f64) -> Option<()> {
        let value = self.pop_number()?;
        self.push(Value::Real(rule(value)))
    }

    /// Applies a rule that leaves integers as they are.
    fn rounded(&mut self, rule: impl Fn(f64) -> f64) -> Option<()> {
        match self.pop()? {
            Value::Real(value) => self.push(Value::Real(rule(value))),
            value @ Value::Int(_) => self.push(value),
            Value::Bool(_) => None,
        }
    }

    /// Computes with integers if both values are and the result fits, else with real numbers.
    fn arithmetic(
        &mut self,
        ints: impl Fn(i32, i32) -> Option<i32>,
        reals: impl Fn(f64, f64) -> f64,
    ) -> Option<()> {
        let (b, a) = (self.pop()?, self.pop()?);
        if let (Value::Int(a), Value::Int(b)) = (a, b)
            && let Some(result) = ints(a, b)
        {
            return self.push(Value::Int(result));
        }
        self.push(Value::Real(reals(a.number()?, b.number()?)))
    }

    fn compare(&mut self, rule: impl Fn(&f64, &f64) -> bool) -> Option<()> {
        let (b, a) = (self.pop_number()?, self.pop_number()?);
        self.push(Value::Bool(rule(&a, &b)))
    }

    fn pop_equal(&mut self) -> Option<bool> {
        let (b, a) = (self.pop()?, self.pop()?);
        Some(match (a, b) {
            (Value::Bool(a), Value::Bool(b)) => a == b,
            _ => a.number().is_some() && a.number() == b.number(),
        })
    }

    fn logic(
        &mut self,
        bools: impl Fn(bool, bool) -> bool,
        ints: impl Fn(i32, i32) -> i32,
    ) -> Option<()> {
        let (b, a) = (self.pop()?, self.pop()?);
        self.push(match (a, b) {
            (Value::Bool(a), Value::Bool(b)) => Value::Bool(bools(a, b)),
            _ => Value::Int(ints(a.int()?, b.int()?)),
        })
    }

    fn execute(&mut self, operator: Operator) -> Option<()> {
        match operator {
            // The program handles skips itself.
            Operator::Skip(_) | Operator::SkipUnless(_) => None,
            Operator::Push(value) => self.push(value),
            Operator::Abs => match self.pop()? {
                Value::Int(value) => self.push(match value.checked_abs() {
                    Some(value) => Value::Int(value),
                    None => Value::Real(f64::from(value).abs()),
                }),
                value => self.push(Value::Real(value.number()?.abs())),
            },
            Operator::Neg => match self.pop()? {
                Value::Int(value) => self.push(match value.checked_neg() {
                    Some(value) => Value::Int(value),
                    None => Value::Real(-f64::from(value)),
                }),
                value => self.push(Value::Real(-value.number()?)),
            },
            Operator::Add => self.arithmetic(i32::checked_add, |a, b| a + b),
            Operator::Sub => self.arithmetic(i32::checked_sub, |a, b| a - b),
            Operator::Mul => self.arithmetic(i32::checked_mul, |a, b| a * b),
            Operator::Div => self.arithmetic(|_, _| None, |a, b| a / b),
            Operator::Idiv => {
                let (b, a) = (self.pop_int()?, self.pop_int()?);
                self.push(Value::Int(a.checked_div(b).unwrap_or(0)))
            }
            Operator::Mod => {
                let (b, a) = (self.pop_int()?, self.pop_int()?);
                self.push(Value::Int(a.checked_rem(b).unwrap_or(0)))
            }
            Operator::Atan => {
                let (den, num) = (self.pop_number()?, self.pop_number()?);
                let angle = num.atan2(den).to_degrees();
                self.push(Value::Real(if angle < 0.0 { angle + 360.0 } else { angle }))
            }
            Operator::Exp => {
                let (exponent, base) = (self.pop_number()?, self.pop_number()?);
                self.push(Value::Real(base.powf(exponent)))
            }
            Operator::Sin => self.real(|angle| angle.to_radians().sin()),
            Operator::Cos => self.real(|angle| angle.to_radians().cos()),
            Operator::Ln => self.real(f64::ln),
            Operator::Log => self.real(f64::log10),
            Operator::Sqrt => self.real(f64::sqrt),
            Operator::Cvr => self.real(|value| value),
            Operator::Cvi => {
                let value = self.pop_int()?;
                self.push(Value::Int(value))
            }
            Operator::Ceiling => self.rounded(f64::ceil),
            Operator::Floor => self.rounded(f64::floor),
            Operator::Truncate => self.rounded(f64::trunc),
            Operator::Round => self.rounded(|value| (value + 0.5).floor()),
            Operator::Eq => {
                let equal = self.pop_equal()?;
                self.push(Value::Bool(equal))
            }
            Operator::Ne => {
                let equal = self.pop_equal()?;
                self.push(Value::Bool(!equal))
            }
            Operator::Ge => self.compare(f64::ge),
            Operator::Gt => self.compare(f64::gt),
            Operator::Le => self.compare(f64::le),
            Operator::Lt => self.compare(f64::lt),
            Operator::And => self.logic(|a, b| a && b, |a, b| a & b),
            Operator::Or => self.logic(|a, b| a || b, |a, b| a | b),
            Operator::Xor => self.logic(|a, b| a != b, |a, b| a ^ b),
            Operator::Not => match self.pop()? {
                Value::Bool(value) => self.push(Value::Bool(!value)),
                value => self.push(Value::Int(!value.int()?)),
            },
            Operator::Bitshift => {
                let (shift, value) = (self.pop_int()?, self.pop_int()?);
                let bits = value.cast_unsigned();
                let shifted = if shift >= 0 {
                    bits.checked_shl(shift.unsigned_abs())
                } else {
                    bits.checked_shr(shift.unsigned_abs())
                };
                self.push(Value::Int(shifted.unwrap_or(0).cast_signed()))
            }
            Operator::Pop => self.pop().map(|_| ()),
            Operator::Dup => {
                let value = *self.used().last()?;
                self.push(value)
            }
            Operator::Exch => {
                let (b, a) = (self.pop()?, self.pop()?);
                self.push(b)?;
                self.push(a)
            }
            Operator::Copy => {
                let count = self.pop_count()?;
                let start = self.len.checked_sub(count)?;
                let end = self.len + count;
                if end > STACK_SIZE {
                    return None;
                }
                self.values.copy_within(start..self.len, self.len);
                self.len = end;
                Some(())
            }
            Operator::Index => {
                let depth = self.pop_count()?;
                let value = *self.used().iter().rev().nth(depth)?;
                self.push(value)
            }
            Operator::Roll => {
                let shift = self.pop_int()?;
                let count = self.pop_count()?;
                let start = self.len.checked_sub(count)?;
                if count > 0 {
                    // At most the size of the stack, so neither conversion can fail.
                    let size = i32::try_from(count).ok()?;
                    let shift = usize::try_from(shift.rem_euclid(size)).ok()?;
                    self.values[start..self.len].rotate_right(shift);
                }
                Some(())
            }
        }
    }

    /// Writes the topmost values; if there are too few, the rest stays as it is.
    fn write_top(&self, results: &mut [f32]) {
        let values = self.used();
        let start = values.len().saturating_sub(results.len());
        for (result, value) in results.iter_mut().zip(&values[start..]) {
            *result = value.number().unwrap_or(0.0) as f32;
        }
    }
}

/// Loads a function, or takes it from the cache.
pub(super) fn load(scope: &Scope<'_>, object: &Object) -> Result<Arc<Function>, ResourceError> {
    match scope.cached(Kind::Function, object, build)? {
        Cached::Function(function) => Ok(function),
        _ => Err(WRONG_KIND),
    }
}

fn build(scope: &Scope<'_>, object: &Object) -> Result<Loaded, ResourceError> {
    let function = match object {
        // Default stands for the transfer function of the device, which changes nothing here.
        Object::Name(name) if *name == "Identity" || *name == "Default" => Function::identity(),
        Object::Array(items) => match &***items {
            [] => return Err(ResourceError::Missing("function")),
            [only] => {
                let function = load_part(scope, only)?;
                return Ok((Cached::Function(function), 0));
            }
            items => read_array(scope, items)?,
        },
        Object::Dict(_) | Object::Stream(_) => read(scope, object)?,
        Object::Null => return Err(ResourceError::Missing("function")),
        _ => return Err(ResourceError::Invalid("function")),
    };
    let cost = function.cost();
    Ok((Cached::Function(Arc::new(function)), cost))
}

/// Loads a function inside another one. Arrays are not allowed there; nested ones could take
/// forever to evaluate.
fn load_part(scope: &Scope<'_>, object: &Object) -> Result<Arc<Function>, ResourceError> {
    if scope.resolve(object).as_array().is_some() {
        return Err(ResourceError::Invalid("array of functions"));
    }
    load(scope, object)
}

fn read_array(scope: &Scope<'_>, items: &[Object]) -> Result<Function, ResourceError> {
    if items.len() > MAX_ARITY {
        return Err(ResourceError::LimitExceeded("functions in an array"));
    }
    let functions = items
        .iter()
        .map(|item| load_part(scope, item))
        .collect::<Result<Box<[_]>, _>>()?;
    Ok(Function {
        inputs: functions
            .iter()
            .map(|function| function.inputs)
            .max()
            .unwrap_or(1),
        outputs: functions.len(),
        domain: Box::default(),
        range: Box::default(),
        rule: Rule::Array(functions),
    })
}

fn read(scope: &Scope<'_>, object: &Object) -> Result<Function, ResourceError> {
    const NO_DICT: ResourceError = ResourceError::Invalid("function");
    let dict = object.as_dict().ok_or(NO_DICT)?;
    let domain = intervals(scope, dict, "Domain").map(sorted);
    let range = intervals(scope, dict, "Range").map(sorted);
    match scope.int(dict, "FunctionType") {
        Some(0) => read_sampled(scope, object, dict, domain, range),
        Some(2) => read_exponential(scope, dict, domain, range),
        Some(3) => read_stitching(scope, dict, domain, range),
        Some(4) => read_calculator(scope, object, domain, range),
        Some(_) => Err(ResourceError::Unsupported("function type")),
        None => Err(ResourceError::Missing("function type")),
    }
}

fn read_sampled(
    scope: &Scope<'_>,
    object: &Object,
    dict: &Dict,
    domain: Option<Box<[Interval]>>,
    range: Option<Box<[Interval]>>,
) -> Result<Function, ResourceError> {
    let stream = object
        .as_stream()
        .ok_or(ResourceError::Missing("samples of a function"))?;
    let sizes: Vec<i64> = match scope.get(dict, "Size") {
        Object::Array(items) => items
            .iter()
            .map(|item| scope.resolve(item).as_int().unwrap_or(0))
            .collect(),
        // With one input, some files have a plain number.
        size => vec![size.as_int().ok_or(ResourceError::Missing("Size"))?],
    };
    let domain = domain.unwrap_or_else(|| vec![[0.0, 1.0]; sizes.len()].into());
    let decode = intervals(scope, dict, "Decode");
    let range = range
        .or_else(|| decode.clone().map(sorted))
        .ok_or(ResourceError::Missing("Range"))?;
    check_arity(domain.len(), range.len())?;
    if sizes.len() < domain.len() {
        return Err(ResourceError::Invalid("Size"));
    }
    let bits = scope.int(dict, "BitsPerSample").unwrap_or(8);
    let bits = usize::try_from(bits)
        .ok()
        .filter(|bits| (1..=32).contains(bits))
        .ok_or(ResourceError::Invalid("BitsPerSample"))?;

    const TOO_LARGE: ResourceError = ResourceError::LimitExceeded("samples of a function");
    let encode = intervals(scope, dict, "Encode").unwrap_or_default();
    let mut points = 1_usize;
    let mut axes = Vec::with_capacity(domain.len());
    for (number, size) in sizes.iter().take(domain.len()).enumerate() {
        let size = usize::try_from(*size)
            .ok()
            .filter(|size| *size > 0)
            .ok_or(ResourceError::Invalid("Size"))?;
        axes.push(Axis {
            size,
            stride: points,
            encode: encode
                .get(number)
                .copied()
                .unwrap_or([0.0, (size - 1) as f32]),
        });
        points = points.checked_mul(size).ok_or(TOO_LARGE)?;
    }
    let bytes = points
        .checked_mul(range.len())
        .and_then(|samples| samples.checked_mul(bits))
        .ok_or(TOO_LARGE)?
        .div_ceil(8);
    if bytes > scope.limits().max_function_samples {
        return Err(TOO_LARGE);
    }
    let mut data = scope.stream_bytes(stream);
    if data.len() < bytes {
        scope.warn("a sampled function has fewer samples than it says");
    }
    data.truncate(bytes);
    data.shrink_to_fit();
    let decode = decode.unwrap_or_default();
    let decode = range
        .iter()
        .enumerate()
        .map(|(number, range)| decode.get(number).unwrap_or(range))
        .copied()
        .collect();
    Ok(Function {
        inputs: domain.len(),
        outputs: range.len(),
        domain,
        range,
        rule: Rule::Sampled(Sampled {
            axes: axes.into(),
            decode,
            bits,
            is_cubic: scope.int(dict, "Order") == Some(3),
            data,
        }),
    })
}

fn read_exponential(
    scope: &Scope<'_>,
    dict: &Dict,
    domain: Option<Box<[Interval]>>,
    range: Option<Box<[Interval]>>,
) -> Result<Function, ResourceError> {
    let starts = scope.numbers(dict, "C0").unwrap_or_else(|| vec![0.0]);
    let ends = scope.numbers(dict, "C1").unwrap_or_else(|| vec![1.0]);
    let outputs = starts.len().max(ends.len());
    check_arity(1, outputs)?;
    let ends = (0..outputs)
        .map(|number| {
            [
                starts.get(number).copied().unwrap_or(0.0),
                ends.get(number).copied().unwrap_or(1.0),
            ]
        })
        .collect();
    Ok(Function {
        inputs: 1,
        outputs,
        domain: domain.unwrap_or_else(unit_domain),
        range: range.unwrap_or_default(),
        rule: Rule::Exponential {
            ends,
            exponent: scope.number(dict, "N").unwrap_or(1.0),
        },
    })
}

fn read_stitching(
    scope: &Scope<'_>,
    dict: &Dict,
    domain: Option<Box<[Interval]>>,
    range: Option<Box<[Interval]>>,
) -> Result<Function, ResourceError> {
    let parts = scope.get(dict, "Functions");
    let functions = parts
        .as_array()
        .ok_or(ResourceError::Missing("Functions"))?
        .iter()
        .map(|part| load_part(scope, part))
        .collect::<Result<Box<[_]>, _>>()?;
    let outputs = functions
        .iter()
        .map(|function| function.outputs)
        .max()
        .ok_or(ResourceError::Missing("Functions"))?;
    let mut bounds = scope.numbers(dict, "Bounds").unwrap_or_default();
    if bounds.len() + 1 < functions.len() {
        scope.warn("a stitching function has too few bounds");
    }
    bounds.truncate(functions.len() - 1);
    Ok(Function {
        inputs: 1,
        outputs,
        domain: domain.unwrap_or_else(unit_domain),
        range: range.unwrap_or_default(),
        rule: Rule::Stitching {
            functions,
            bounds: bounds.into(),
            encode: intervals(scope, dict, "Encode").unwrap_or_default(),
        },
    })
}

fn read_calculator(
    scope: &Scope<'_>,
    object: &Object,
    domain: Option<Box<[Interval]>>,
    range: Option<Box<[Interval]>>,
) -> Result<Function, ResourceError> {
    let stream = object
        .as_stream()
        .ok_or(ResourceError::Missing("calculator program"))?;
    let program = Program::compile(&scope.stream_bytes(stream))?;
    let domain = domain.ok_or(ResourceError::Missing("Domain"))?;
    check_arity(domain.len(), 1)?;
    let outputs = range.as_ref().map_or_else(
        || {
            // The number of results is only known by trying.
            scope.warn("a calculator function has no range");
            let middle: Vec<f32> = domain.iter().map(|[a, b]| a / 2.0 + b / 2.0).collect();
            program.run(&middle).len
        },
        |range| range.len(),
    );
    check_arity(domain.len(), outputs)?;
    Ok(Function {
        inputs: domain.len(),
        outputs,
        domain,
        range: range.unwrap_or_default(),
        rule: Rule::Calculator(program),
    })
}

fn check_arity(inputs: usize, outputs: usize) -> Result<(), ResourceError> {
    if inputs == 0 || outputs == 0 {
        return Err(ResourceError::Invalid("number of inputs or outputs"));
    }
    if inputs > MAX_ARITY || outputs > MAX_ARITY {
        return Err(ResourceError::LimitExceeded("inputs or outputs"));
    }
    Ok(())
}

fn unit_domain() -> Box<[Interval]> {
    Box::new([[0.0, 1.0]])
}

/// Reads pairs of numbers, or `None` if there are none.
fn intervals(scope: &Scope<'_>, dict: &Dict, key: &str) -> Option<Box<[Interval]>> {
    let numbers = scope.numbers(dict, key)?;
    let (pairs, _) = numbers.as_chunks::<2>();
    (!pairs.is_empty()).then(|| pairs.into())
}

/// Puts the smaller end of each interval first.
fn sorted(mut intervals: Box<[Interval]>) -> Box<[Interval]> {
    for [low, high] in &mut intervals {
        if *low > *high {
            std::mem::swap(low, high);
        }
    }
    intervals
}

#[cfg(test)]
mod tests {
    use super::super::loader::testing::{loader, object, stream};
    use super::*;

    fn eval<const N: usize>(function: &Object, input: &[f32]) -> [f32; N] {
        let mut output = [f32::NAN; N];
        loader()
            .function(function)
            .expect("a function")
            .eval(input, &mut output);
        output
    }

    fn sampled(dict: &str, data: &[u8]) -> Object {
        Object::Stream(stream(&format!("<< /FunctionType 0 {dict} >>"), data))
    }

    /// Runs a calculator program without inputs of its own, and returns the results.
    fn calculate<const N: usize>(program: &str) -> [f32; N] {
        let range = "-100000 100000 ".repeat(N);
        let dict = format!("<< /FunctionType 4 /Domain [0 1] /Range [{range}] >>");
        let source = format!("{{ pop {program} }}");
        eval(&Object::Stream(stream(&dict, source.as_bytes())), &[0.0])
    }

    fn assert_near(got: &[f32], want: &[f32]) {
        assert_eq!(got.len(), want.len());
        for (a, b) in got.iter().zip(want) {
            assert!((a - b).abs() < 1e-3, "got {got:?}, want {want:?}");
        }
    }

    #[test]
    fn sampled_functions_interpolate_and_clip() {
        let function = sampled(
            "/Domain [0 1] /Range [0 1 0 10] /Size [2] /BitsPerSample 8",
            &[0, 255, 255, 0],
        );
        assert_near(&eval::<2>(&function, &[0.25]), &[0.25, 7.5]);
        assert_near(&eval::<2>(&function, &[-3.0]), &[0.0, 10.0]);
        assert_near(&eval::<2>(&function, &[f32::NAN]), &[0.0, 10.0]);
    }

    #[test]
    fn samples_of_all_sizes_are_read() {
        for (bits, data) in [
            (1, vec![0b0100_0000]),
            (2, vec![0b0011_0000]),
            (4, vec![0x0f, 0]),
            (12, vec![0, 0x0f, 0xff, 0, 0]),
            (16, vec![0, 0, 0xff, 0xff, 0, 0]),
            (24, [[0; 3], [0xff; 3], [0; 3]].concat()),
            (32, [[0; 4], [0xff; 4], [0; 4]].concat()),
        ] {
            let dict = format!("/Domain [0 2] /Range [0 1] /Size [3] /BitsPerSample {bits}");
            let function = sampled(&dict, &data);
            let got = [0.0, 0.5, 1.0, 1.5, 2.0].map(|x| eval::<1>(&function, &[x])[0]);
            assert_near(&got, &[0.0, 0.5, 1.0, 0.5, 0.0]);
        }
    }

    #[test]
    fn the_first_input_varies_fastest() {
        let function = sampled(
            "/Domain [0 1 0 1] /Range [0 255] /Size [2 2] /BitsPerSample 8",
            &[0, 10, 20, 30],
        );
        assert_near(&eval::<1>(&function, &[1.0, 0.0]), &[10.0]);
        assert_near(&eval::<1>(&function, &[0.0, 1.0]), &[20.0]);
        assert_near(&eval::<1>(&function, &[0.5, 0.5]), &[15.0]);
    }

    #[test]
    fn many_inputs_and_cubic_order_keep_straight_lines() {
        // The sample at each corner is the number of inputs that are 1.
        let data: Vec<u8> = (0..256_u32).map(|n| n.count_ones() as u8).collect();
        let domain = "0 1 ".repeat(8);
        let size = "2 ".repeat(8);
        let function = sampled(
            &format!("/Domain [{domain}] /Range [0 255] /Size [{size}] /BitsPerSample 8"),
            &data,
        );
        let input = [0.1, 0.9, 0.3, 0.5, 0.2, 0.7, 0.4, 0.6];
        assert_near(&eval::<1>(&function, &input), &[3.7]);

        let cubic = sampled(
            "/Domain [0 1] /Range [0 255] /Size [5] /BitsPerSample 8 /Order 3",
            &[0, 40, 80, 120, 160],
        );
        for x in [0.0, 0.1, 0.45, 0.9, 1.0] {
            assert_near(&eval::<1>(&cubic, &[x]), &[160.0 * x]);
        }
    }

    #[test]
    fn damaged_sampled_functions() {
        let loader = loader();
        let short = sampled(
            "/Domain [0 1] /Range [0 1] /Size [4] /BitsPerSample 8",
            &[255],
        );
        let function = loader.function(&short).expect("function");
        let mut out = [9.0; 2];
        function.eval(&[1.0], &mut out);
        assert_eq!(out, [0.0; 2]);
        assert_eq!(loader.diagnostics().take().len(), 1);
        let huge = sampled(
            "/Domain [0 1 0 1] /Range [0 1] /Size [2000000000 2000000000] /BitsPerSample 32",
            &[],
        );
        assert!(matches!(
            loader.function(&huge),
            Err(ResourceError::LimitExceeded(_))
        ));
    }

    #[test]
    fn exponential_and_stitching() {
        let square = "<< /FunctionType 2 /Domain [0 1] /C0 [0 1] /C1 [1 0] /N 2 >>";
        assert_near(&eval::<2>(&object(square), &[0.5]), &[0.25, 0.75]);
        let stitched = object(&format!(
            "<< /FunctionType 3 /Domain [0 1] /Functions [{square} {square}] \
             /Bounds [0.5] /Encode [0 1 1 0] >>"
        ));
        assert_near(&eval::<2>(&stitched, &[0.25]), &[0.25, 0.75]);
        assert_near(&eval::<2>(&stitched, &[0.5]), &[1.0, 0.0]);
        assert_near(&eval::<2>(&stitched, &[1.0]), &[0.0, 1.0]);
    }

    #[test]
    fn arrays_and_identity() {
        let one = |end| format!("<< /FunctionType 2 /Domain [0 1] /C1 [{end}] /N 1 >>");
        let array = object(&format!("[{} {}]", one(2), one(4)));
        assert_near(&eval::<3>(&array, &[0.5]), &[1.0, 2.0, 0.0]);
        assert_near(
            &eval::<2>(&Object::name("Identity"), &[0.5, 0.7]),
            &[0.5, 0.7],
        );
    }

    #[test]
    fn calculator_arithmetic() {
        assert_near(
            &calculate::<4>("3 4 add 3 4 sub 3 4 mul 3 4 div"),
            &[7.0, -1.0, 12.0, 0.75],
        );
        assert_near(
            &calculate::<4>("-7 2 idiv -7 2 mod 7 0 idiv 7 0 mod"),
            &[-3.0, -1.0, 0.0, 0.0],
        );
        assert_near(
            &calculate::<4>("-5 abs 5 neg 2.5 round -2.5 round"),
            &[5.0, -5.0, 3.0, -2.0],
        );
        assert_near(
            &calculate::<4>("1.5 ceiling -1.5 floor -1.5 truncate -1.9 cvi"),
            &[2.0, -2.0, -1.0, -1.0],
        );
        assert_near(
            &calculate::<4>("30 sin 60 cos 0 1 atan -1 0 atan"),
            &[0.5, 0.5, 0.0, 270.0],
        );
        assert_near(
            &calculate::<4>("2 10 exp 100 log 1 ln 16 sqrt"),
            &[1024.0, 2.0, 0.0, 4.0],
        );
        assert_near(&calculate::<2>("5 cvr 1 1e3"), &[1.0, 1000.0]);
    }

    #[test]
    fn calculator_logic() {
        let bits = calculate::<4>("12 10 and 12 10 or 12 10 xor 5 not");
        assert_near(&bits, &[8.0, 14.0, 6.0, -6.0]);
        assert_near(&calculate::<2>("1 3 bitshift 16 -2 bitshift"), &[8.0, 4.0]);
        for (condition, holds) in [
            ("1 1.0 eq", true),
            ("1 2 ne", true),
            ("1 2 gt", false),
            ("2 2 ge", true),
            ("1 2 lt", true),
            ("3 2 le", false),
            ("true false and", false),
            ("true false or", true),
            ("true true xor", false),
            ("false not", true),
        ] {
            let program = format!("{condition} {{ 1 }} {{ 0 }} ifelse");
            let want = if holds { 1.0 } else { 0.0 };
            assert_near(&calculate::<1>(&program), &[want]);
        }
        let nested = "5 true { false { 1 add } if 2 mul } if % comment }";
        assert_near(&calculate::<1>(&format!("{nested}\n")), &[10.0]);
    }

    #[test]
    fn calculator_stack() {
        assert_near(&calculate::<3>("1 2 3 3 1 roll"), &[3.0, 1.0, 2.0]);
        assert_near(&calculate::<3>("1 2 3 3 -1 roll"), &[2.0, 3.0, 1.0]);
        assert_near(&calculate::<4>("1 2 2 copy"), &[1.0, 2.0, 1.0, 2.0]);
        assert_near(&calculate::<4>("7 8 dup 2 index"), &[7.0, 8.0, 8.0, 7.0]);
        assert_near(&calculate::<2>("1 2 exch"), &[2.0, 1.0]);
    }

    #[test]
    fn broken_programs_do_no_harm() {
        // Errors while running keep what was computed before.
        assert_near(&calculate::<1>("4 add"), &[0.0]);
        assert_near(&calculate::<1>("4 200 copy"), &[4.0]);
        assert_near(&calculate::<1>(&"1 ".repeat(200)), &[1.0]);
        let dict = "<< /FunctionType 4 /Domain [0 1] /Range [0 1] >>";
        for source in [
            "",
            "1",
            "{ { 1 }",
            "{ { 1 } }",
            "{ unknown }",
            "{ {1} {2} if }",
        ] {
            let program = Object::Stream(stream(dict, source.as_bytes()));
            assert!(loader().function(&program).is_err(), "{source}");
        }
        let deep = format!("{}1", "{".repeat(100_000));
        let program = Object::Stream(stream(dict, deep.as_bytes()));
        assert!(loader().function(&program).is_err());
    }
}
