//! Pretty-printer for Java expressions with precedence and name formatting.

use crate::ir::expr::*;
use crate::types::java_type::{binary_name_to_source, JavaType};

// ── IndentWriter ──────────────────────────────────────────────────────────

pub struct IndentWriter {
    buf: String,
    indent: usize,
    step: usize,
}

impl IndentWriter {
    pub fn new(indent_size: usize) -> Self {
        IndentWriter {
            buf: String::new(),
            indent: 0,
            step: indent_size,
        }
    }

    pub fn indent(&mut self) {
        self.indent += self.step;
    }
    pub fn dedent(&mut self) {
        self.indent = self.indent.saturating_sub(self.step);
    }

    pub fn line(&mut self, s: &str) {
        for _ in 0..self.indent {
            self.buf.push(' ');
        }
        self.buf.push_str(s);
        self.buf.push('\n');
    }

    pub fn push_str(&mut self, s: &str) {
        self.buf.push_str(s);
    }

    /// Current length of the emitted buffer — use with `drop_line_if` to
    /// retroactively remove a line emitted after this point.
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// If the first line emitted after byte offset `from` satisfies `pred`,
    /// remove that line from the buffer.  Used to suppress redundant
    /// synthesised assignments (e.g. a catch parameter's self-assignment).
    pub fn drop_line_if<F: Fn(&str) -> bool>(&mut self, from: usize, pred: F) {
        if from >= self.buf.len() {
            return;
        }
        let tail = &self.buf[from..];
        let Some(nl) = tail.find('\n') else { return };
        let first = &tail[..nl];
        if pred(first) {
            self.buf.replace_range(from..from + nl + 1, "");
        }
    }

    pub fn finish(self) -> String {
        self.buf
    }
}

// ── Expression rendering ──────────────────────────────────────────────────

/// If `expr` is an integer constant, return it as a Java boolean literal.
/// `iconst_0` / `iconst_1` are how javac encodes `false` / `true`.
fn int_const_as_bool(expr: &Expr) -> Option<&'static str> {
    if let Expr::Const(c) = expr {
        if let crate::ir::expr::ConstValue::Int(i) = c.value {
            return Some(if i != 0 { "true" } else { "false" });
        }
    }
    None
}

/// Render a value being stored into a location with the given field
/// descriptor, mapping integer constants to `true`/`false` for `Z`.
fn render_value_for_descriptor(value: &Expr, descriptor: &str) -> String {
    if descriptor == "Z" {
        if let Some(b) = int_const_as_bool(value) {
            return b.to_string();
        }
    }
    render_expr(value)
}

/// Render an expression to a String.
pub fn render_expr(expr: &Expr) -> String {
    render_expr_prec(expr, 15) // 15 = lowest precedence
}

fn render_expr_prec(expr: &Expr, parent_prec: u8) -> String {
    let mut output = String::new();
    write_expr(expr, parent_prec, &mut output);
    output
}

/// Write recursive expression forms into one buffer. Specialized bootstrap
/// expressions still use their own source-recovery helpers.
fn write_expr(expr: &Expr, parent_prec: u8, output: &mut String) {
    let parentheses = expr.precedence() > parent_prec;
    if parentheses {
        output.push('(');
    }
    match expr {
        Expr::BinOp(BinOp::LCmp, left, right) => {
            output.push_str("Long.compare(");
            write_expr(left, 15, output);
            output.push_str(", ");
            write_expr(right, 15, output);
            output.push(')');
        }
        Expr::BinOp(
            op @ (BinOp::FCmpG | BinOp::FCmpL | BinOp::DCmpG | BinOp::DCmpL),
            left,
            right,
        ) => {
            // cmpl and cmpg differ on NaN. Both consider signed zero equal.
            // Capture nontrivial operands exactly once, in evaluation order.
            let greater = matches!(op, BinOp::FCmpG | BinOp::DCmpG);
            let simple = |e: &Expr| matches!(e, Expr::LocalVar(_) | Expr::Const(_));
            let inline = simple(left) && simple(right);
            let (a, b) = if inline {
                (render_expr(left), render_expr(right))
            } else {
                output.push_str(
                    "((java.util.function.ToIntBiFunction<Double, Double>) (($cmpA, $cmpB) -> ",
                );
                ("$cmpA.doubleValue()".into(), "$cmpB.doubleValue()".into())
            };
            let (test, yes, no) = if greater { ("<", -1, 1) } else { (">", 1, -1) };
            output.push_str(&format!("({a} == {b} ? 0 : {a} {test} {b} ? {yes} : {no})"));
            if !inline {
                output.push_str(")).applyAsInt((double) ");
                write_expr(left, 1, output);
                output.push_str(", (double) ");
                write_expr(right, 1, output);
                output.push(')');
            }
        }
        Expr::BinOp(op, left, right) => {
            write_expr(left, op.precedence(), output);
            output.push(' ');
            output.push_str(op.symbol());
            output.push(' ');
            write_expr(right, op.precedence(), output);
        }
        Expr::UnOp(op, value) => {
            output.push_str(op.symbol());
            write_expr(value, 1, output);
        }
        Expr::Cast(kind, ty, value) => {
            output.push('(');
            output.push_str(&if *kind == CastKind::CheckCast {
                render_type(ty)
            } else {
                render_cast_type(*kind).to_string()
            });
            output.push(')');
            write_expr(value, 1, output);
        }
        Expr::InstanceOf(value, ty) => {
            write_expr(value, 6, output);
            output.push_str(" instanceof ");
            output.push_str(&render_type(ty));
        }
        Expr::Field {
            dir: FieldDir::Get,
            owner,
            name,
            object,
            ..
        } => {
            if let Some(object) = object {
                write_expr(object, 0, output);
            } else {
                output.push_str(&simple_name(owner));
            }
            output.push('.');
            output.push_str(name);
        }
        Expr::Invoke {
            kind,
            owner,
            name,
            object,
            args,
            ..
        } => {
            if *kind == InvokeKind::Static || object.is_none() {
                output.push_str(&simple_name(owner));
            } else {
                write_expr(object.as_ref().unwrap(), 0, output);
            }
            output.push('.');
            output.push_str(name);
            output.push('(');
            write_args(args, output);
            output.push(')');
        }
        Expr::New {
            class_name, args, ..
        } => {
            output.push_str("new ");
            output.push_str(&simple_name(class_name));
            output.push('(');
            write_args(args, output);
            output.push(')');
        }
        Expr::Assign { lhs, rhs } => {
            write_expr(lhs, 14, output);
            output.push_str(" = ");
            write_expr(rhs, 15, output);
        }
        Expr::ArrayLength(value) => {
            write_expr(value, 0, output);
            output.push_str(".length");
        }
        Expr::Throw(value) | Expr::Return(Some(value)) => {
            output.push_str(if matches!(expr, Expr::Throw(_)) {
                "throw "
            } else {
                "return "
            });
            write_expr(value, 15, output);
        }
        _ => output.push_str(&render_expr_inner(expr)),
    }
    if parentheses {
        output.push(')');
    }
}

fn write_args(args: &[Expr], output: &mut String) {
    for (index, argument) in args.iter().enumerate() {
        if index != 0 {
            output.push_str(", ");
        }
        write_expr(argument, 15, output);
    }
}

fn render_expr_inner(expr: &Expr) -> String {
    match expr {
        // ── leaves ────────────────────────────────────────────────────
        Expr::Null => "null".into(),
        Expr::This(_) => "this".into(),
        Expr::Name(name) => name.clone(),

        Expr::Const(c) => render_const(c),

        Expr::LocalVar(lv) => {
            if let Some(name) = &lv.name {
                name.clone()
            } else {
                format!("var{}", lv.slot)
            }
        }

        Expr::Ternary {
            cond,
            then_expr,
            else_expr,
        } => {
            let cond = match cond {
                TernaryCondition::Rendered(cond) => cond.clone(),
                TernaryCondition::Expression(cond) => render_expr(cond),
            };
            // `?:` is right-associative: the false arm may nest another
            // ternary without parentheses, the true arm may not.
            format!(
                "{} ? {} : {}",
                cond,
                render_expr_prec(then_expr, 12),
                render_expr_prec(else_expr, 13)
            )
        }

        Expr::Coalesce { value, fallback } => format!(
            "java.util.Optional.ofNullable({}).orElseGet(() -> {})",
            render_expr(value),
            render_expr(fallback)
        ),
        Expr::SwitchExpression { selector, arms } => {
            let rendered_arms = arms
                .iter()
                .map(|(value, expr)| match value {
                    Some(value) => format!("case {value} -> {};", render_expr(expr)),
                    None => format!("default -> {};", render_expr(expr)),
                })
                .collect::<Vec<_>>()
                .join(" ");
            format!("switch ({}) {{ {} }}", render_expr(selector), rendered_arms)
        }

        Expr::Field {
            dir: FieldDir::Put,
            owner,
            name,
            object,
            value,
            descriptor,
        } => {
            let lhs = match object {
                Some(obj) => format!("{}.{}", render_expr_prec(obj, 0), name),
                None => format!("{}.{}", simple_name(owner), name),
            };
            // A boolean field assigned from iconst_0/1 should read false/true.
            let rhs = value
                .as_ref()
                .map(|v| render_value_for_descriptor(v, descriptor))
                .unwrap_or_default();
            format!("{} = {}", lhs, rhs)
        }

        Expr::InvokeDynamic {
            name,
            args,
            concat_recipe,
            lambda_body,
            ..
        } => {
            // Desugar Java 9+ string concatenation factory into + chain.
            if name == "makeConcatWithConstants" || name == "makeConcat" {
                let strip = |a: &Expr| -> String {
                    if let Expr::Invoke {
                        kind: InvokeKind::Static,
                        owner,
                        name: vname,
                        args: vargs,
                        ..
                    } = a
                    {
                        if vname == "valueOf" && owner == "java/lang/String" && vargs.len() == 1 {
                            return render_expr(&vargs[0]);
                        }
                    }
                    render_expr(a)
                };

                if let Some(recipe) = concat_recipe {
                    let mut result = String::new();
                    let mut literal = String::new();
                    let mut arg_it = args.iter();

                    for ch in recipe.chars() {
                        match ch {
                            '\u{0001}' => {
                                if !literal.is_empty() {
                                    if !result.is_empty() {
                                        result.push_str(" + ");
                                    }
                                    result.push('"');
                                    result.push_str(
                                        &literal
                                            .replace('\\', "\\\\")
                                            .replace('"', "\\\"")
                                            .replace('\n', "\\n")
                                            .replace('\r', "\\r")
                                            .replace('\t', "\\t"),
                                    );
                                    result.push('"');
                                    literal.clear();
                                }
                                if let Some(arg) = arg_it.next() {
                                    if !result.is_empty() {
                                        result.push_str(" + ");
                                    }
                                    result.push_str(&strip(arg));
                                }
                            }
                            '\u{0002}' => {
                                // Static BSM constant — fall back to plain join
                                let parts: Vec<String> = args.iter().map(strip).collect();
                                return parts.join(" + ");
                            }
                            c => literal.push(c),
                        }
                    }
                    if !literal.is_empty() {
                        if !result.is_empty() {
                            result.push_str(" + ");
                        }
                        result.push('"');
                        result.push_str(
                            &literal
                                .replace('\\', "\\\\")
                                .replace('"', "\\\"")
                                .replace('\n', "\\n")
                                .replace('\r', "\\r")
                                .replace('\t', "\\t"),
                        );
                        result.push('"');
                    }
                    if !result.is_empty() {
                        return result;
                    }
                }

                // Fallback: no recipe — chain args with +.
                if !args.is_empty() {
                    let parts: Vec<String> = args.iter().map(strip).collect();
                    return parts.join(" + ");
                }
            }

            // Desugar LambdaMetafactory invokedynamic → () -> expr
            // Look up the pre-compiled lambda body by bootstrap_attr_index.
            if let Some(lambda) = lambda_body {
                return match lambda {
                    LambdaBootstrap::Lambda(body) => body.to_string(),
                    LambdaBootstrap::KotlinLambda { body, .. } => body.to_string(),
                    LambdaBootstrap::MethodReference {
                        reference_kind,
                        owner,
                        name,
                        ..
                    } => match *reference_kind {
                        // REF_newInvokeSpecial
                        8 => format!("{}::new", simple_name(owner)),
                        // REF_invokeStatic
                        6 => format!("{}::{}", simple_name(owner), name),
                        // A captured call-site argument is the receiver of a bound
                        // virtual/interface/special method reference.
                        5 | 7 | 9 if !args.is_empty() => {
                            format!("{}::{}", render_expr_prec(&args[0], 0), name)
                        }
                        5 | 7 | 9 => format!("{}::{}", simple_name(owner), name),
                        _ => format!(
                            "/*method-handle-{}*/ {}::{}",
                            reference_kind,
                            simple_name(owner),
                            name
                        ),
                    },
                };
            }

            let args_str = args.iter().map(render_expr).collect::<Vec<_>>().join(", ");
            format!("/*invokedynamic*/ {}({})", name, args_str)
        }

        // ── arrays ────────────────────────────────────────────────────
        Expr::ArrayLoad { array, index, .. } => {
            format!("{}[{}]", render_expr_prec(array, 0), render_expr(index))
        }

        Expr::ArrayStore {
            array,
            index,
            value,
        } => {
            format!(
                "{}[{}] = {}",
                render_expr_prec(array, 0),
                render_expr(index),
                render_expr(value)
            )
        }

        Expr::NewArray {
            kind,
            type_,
            dimensions,
            initializer,
        } => {
            // `new Foo[]{a, b, c}` — the size is implied by the element list.
            if let Some(elems) = initializer {
                let inner: Vec<String> = elems.iter().map(render_expr).collect();
                return format!("new {}[]{{{}}}", render_type(type_), inner.join(", "));
            }
            let dims_str = dimensions.iter().map(render_expr).collect::<Vec<_>>();
            if matches!(kind, NewKind::Object) {
                return format!("new {}()", render_type(type_));
            }
            let mut element = type_.clone();
            let trailing = "[]".repeat(element.array_dim as usize);
            element.array_dim = 0;
            format!(
                "new {}[{}]{trailing}",
                render_type(&element),
                dims_str.join("][")
            )
        }

        // ── misc ──────────────────────────────────────────────────────
        Expr::IInc { slot, delta, name } => {
            let fallback = format!("var{}", slot);
            let var = name.as_deref().unwrap_or(&fallback);
            if *delta == 1 {
                format!("{}++", var)
            } else if *delta == -1 {
                format!("{}--", var)
            } else if *delta > 0 {
                format!("{} += {}", var, delta)
            } else {
                format!("{} -= {}", var, -delta)
            }
        }

        Expr::Monitor { enter, object } => {
            if *enter {
                format!("/*monitorenter*/ {}", render_expr(object))
            } else {
                format!("/*monitorexit*/  {}", render_expr(object))
            }
        }

        Expr::Return(None) => "return".into(),

        Expr::Opaque { opcode, offset } => {
            format!("/*opaque opcode=0x{:02x} @{}*/", opcode, offset)
        }
        _ => unreachable!("recursive expression is written directly"),
    }
}

// ── helpers ────────────────────────────────────────────────────────────────

pub(crate) fn quoted_string(text: &str, kotlin: bool) -> String {
    use std::fmt::Write;
    let mut result = String::with_capacity(text.len() + 2);
    result.push('"');
    for c in text.chars() {
        match c {
            '\\' => result.push_str("\\\\"),
            '"' => result.push_str("\\\""),
            '$' if kotlin => result.push_str("\\$"),
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            c if c.is_control() => write!(result, "\\u{:04x}", c as u32).unwrap(),
            _ => result.push(c),
        }
    }
    result.push('"');
    result
}
pub(crate) fn char_literal(value: u16) -> String {
    match value {
        10 => "'\\n'".into(),
        13 => "'\\r'".into(),
        9 => "'\\t'".into(),
        39 => "'\\''".into(),
        92 => "'\\\\'".into(),
        32..=126 => format!("'{}'", value as u8 as char),
        _ => format!("'\\u{value:04x}'"),
    }
}
fn render_const(c: &ConstExpr) -> String {
    match &c.value {
        ConstValue::Int(v) => {
            if c.ty == JavaType::BOOLEAN {
                if *v == 0 {
                    "false".into()
                } else {
                    "true".into()
                }
            } else if c.ty == JavaType::CHAR {
                char_literal(*v as u16)
            } else {
                v.to_string()
            }
        }
        ConstValue::Long(v) => format!("{}L", v),
        ConstValue::Float(v) => format!("{}f", v),
        ConstValue::Double(v) => format!("{}d", v),
        ConstValue::StringRef(s) => quoted_string(s, false),
        ConstValue::ClassRef(s) if s.starts_with('[') => {
            let ty = crate::types::descriptor::parse_field_descriptor(s)
                .map(|(ty, _)| ty.to_string())
                .unwrap_or_else(|_| "Object[]".into());
            format!("{ty}.class")
        }
        ConstValue::ClassRef(s) => format!("{}.class", simple_name(s)),
        ConstValue::Null => "null".into(),
    }
}

pub fn render_type(ty: &JavaType) -> String {
    ty.to_string()
}

fn render_cast_type(kind: CastKind) -> &'static str {
    match kind {
        CastKind::I2L => "long",
        CastKind::I2F => "float",
        CastKind::I2D => "double",
        CastKind::L2I => "int",
        CastKind::L2F => "float",
        CastKind::L2D => "double",
        CastKind::F2I => "int",
        CastKind::F2L => "long",
        CastKind::F2D => "double",
        CastKind::D2I => "int",
        CastKind::D2L => "long",
        CastKind::D2F => "float",
        CastKind::I2B => "byte",
        CastKind::I2C => "char",
        CastKind::I2S => "short",
        CastKind::CheckCast => "",
    }
}

/// `java/lang/String` → `String`
pub fn simple_name(binary: &str) -> String {
    binary_name_to_source(binary.rsplit('/').next().unwrap_or(binary))
}
