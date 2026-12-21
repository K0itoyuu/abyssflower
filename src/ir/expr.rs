/// Expression tree nodes (Exprents) — the output of stack simulation.
///
/// Each node represents a Java expression at the source level.
/// Nodes are heap-allocated via `Box` since expressions form trees,
/// not DAGs, at this stage.
use crate::types::java_type::JavaType;
use std::sync::Arc;

// ── ExprId ────────────────────────────────────────────────────────────────
pub type ExprId = u32;

// ── BinOp ─────────────────────────────────────────────────────────────────
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    // arithmetic
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    // bitwise
    And,
    Or,
    Xor,
    // shifts
    Shl,
    Shr,
    Ushr,
    // comparisons (produce int/boolean)
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    // long/float comparisons (raw, need context to negate)
    LCmp,
    FCmpL,
    FCmpG,
    DCmpL,
    DCmpG,
}

impl BinOp {
    pub fn symbol(self) -> &'static str {
        match self {
            BinOp::Add => "+",
            BinOp::Sub => "-",
            BinOp::Mul => "*",
            BinOp::Div => "/",
            BinOp::Rem => "%",
            BinOp::And => "&",
            BinOp::Or => "|",
            BinOp::Xor => "^",
            BinOp::Shl => "<<",
            BinOp::Shr => ">>",
            BinOp::Ushr => ">>>",
            BinOp::Eq => "==",
            BinOp::Ne => "!=",
            BinOp::Lt => "<",
            BinOp::Le => "<=",
            BinOp::Gt => ">",
            BinOp::Ge => ">=",
            BinOp::LCmp => "/*lcmp*/",
            BinOp::FCmpL => "/*fcmpl*/",
            BinOp::FCmpG => "/*fcmpg*/",
            BinOp::DCmpL => "/*dcmpl*/",
            BinOp::DCmpG => "/*dcmpg*/",
        }
    }

    /// Java operator precedence (lower = tighter).
    pub fn precedence(self) -> u8 {
        match self {
            BinOp::Mul | BinOp::Div | BinOp::Rem => 2,
            BinOp::Add | BinOp::Sub => 3,
            BinOp::Shl | BinOp::Shr | BinOp::Ushr => 4,
            BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => 6,
            BinOp::Eq | BinOp::Ne => 7,
            BinOp::And => 8,
            BinOp::Xor => 9,
            BinOp::Or => 10,
            _ => 0,
        }
    }
}

// ── UnOp ──────────────────────────────────────────────────────────────────
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnOp {
    Neg,     // -x
    BitNot,  // ~x
    BoolNot, // !x
}

impl UnOp {
    pub fn symbol(self) -> &'static str {
        match self {
            UnOp::Neg => "-",
            UnOp::BitNot => "~",
            UnOp::BoolNot => "!",
        }
    }
}

// ── CastKind ──────────────────────────────────────────────────────────────
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CastKind {
    I2L,
    I2F,
    I2D,
    L2I,
    L2F,
    L2D,
    F2I,
    F2L,
    F2D,
    D2I,
    D2L,
    D2F,
    I2B,
    I2C,
    I2S,
    CheckCast, // (SomeClass) expr
}

// ── InvokeKind ────────────────────────────────────────────────────────────
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvokeKind {
    Virtual,
    Special,
    Static,
    Interface,
    Dynamic,
}

/// Source-level form recovered from a LambdaMetafactory bootstrap method.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LambdaBootstrap {
    /// A synthetic `lambda$...` implementation rendered as a lambda expression.
    Lambda(Arc<str>),
    /// A Kotlin synthetic implementation whose leading JVM parameters are
    /// captures supplied by the invokedynamic call site.
    KotlinLambda {
        body: Arc<str>,
        capture_count: usize,
    },
    /// A direct method/constructor reference. The call-site arguments contain
    /// the receiver for bound instance references.
    MethodReference {
        reference_kind: u8,
        owner: String,
        name: String,
        descriptor: String,
        sam_parameter_count: usize,
    },
}

// ── FieldAccess ───────────────────────────────────────────────────────────
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldDir {
    Get,
    Put,
}

// ── NewKind ───────────────────────────────────────────────────────────────
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NewKind {
    Object,                       // new Foo(...)
    PrimitiveArray { atype: u8 }, // new int[n]
    RefArray,                     // new Foo[n]
    MultiArray { dims: u8 },      // new Foo[a][b][c]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TernaryCondition {
    Rendered(String),
    Expression(Box<Expr>),
}

impl From<String> for TernaryCondition {
    fn from(value: String) -> Self {
        Self::Rendered(value)
    }
}

// ── Expr ──────────────────────────────────────────────────────────────────

/// A single Java expression node.
///
/// Sub-expressions are heap-allocated (`Box<Expr>`).  This avoids the need
/// for an arena while keeping the tree owned and self-contained.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expr {
    // ── leaves ────────────────────────────────────────────────────────
    /// Integer / long / float / double / string / class literal constant.
    Const(ConstExpr),
    /// Local variable or method parameter reference.
    LocalVar(LocalVarExpr),
    /// `null` literal.
    Null,
    /// `this` reference (slot 0 in instance methods).
    This(String), // binary class name
    /// A resolved source symbol, such as a named object or qualified member.
    Name(String),

    // ── arithmetic / logical ──────────────────────────────────────────
    BinOp(BinOp, Box<Expr>, Box<Expr>),
    UnOp(UnOp, Box<Expr>),

    // ── type coercion / checks ─────────────────────────────────────────
    Cast(CastKind, JavaType, Box<Expr>),
    InstanceOf(Box<Expr>, JavaType),

    /// `cond ? then : else`.
    ///
    /// The condition is stored pre-rendered because it originates from a
    /// branch instruction plus its operand-stack context, which the
    /// expression layer no longer has access to by the time the two arms
    /// have been folded together.
    Ternary {
        cond: TernaryCondition,
        then_expr: Box<Expr>,
        else_expr: Box<Expr>,
    },
    /// Evaluate a nullable value once, using the fallback only when it is null.
    Coalesce {
        value: Box<Expr>,
        fallback: Box<Expr>,
    },
    /// A value-producing JVM tableswitch/lookupswitch.
    SwitchExpression {
        selector: Box<Expr>,
        arms: Vec<(Option<i32>, Expr)>,
    },

    // ── field access ──────────────────────────────────────────────────
    Field {
        dir: FieldDir,
        owner: String, // binary class name
        name: String,
        descriptor: String,
        /// `None` for static fields.
        object: Option<Box<Expr>>,
        value: Option<Box<Expr>>, // only for Put
    },

    // ── method invocation ─────────────────────────────────────────────
    Invoke {
        kind: InvokeKind,
        owner: String,
        name: String,
        descriptor: String,
        /// `None` for static calls.
        object: Option<Box<Expr>>,
        args: Vec<Expr>,
    },

    // ── invokedynamic ─────────────────────────────────────────────────
    InvokeDynamic {
        name: String,
        descriptor: String,
        bootstrap_index: u16,
        args: Vec<Expr>,
        /// Resolved StringConcatFactory recipe, when this call site uses one.
        concat_recipe: Option<String>,
        /// Source form resolved from LambdaMetafactory metadata.
        lambda_body: Option<LambdaBootstrap>,
    },

    // ── array operations ──────────────────────────────────────────────
    ArrayLoad {
        array: Box<Expr>,
        index: Box<Expr>,
        elem_type: JavaType,
    },
    ArrayStore {
        array: Box<Expr>,
        index: Box<Expr>,
        value: Box<Expr>,
    },
    ArrayLength(Box<Expr>),
    NewArray {
        kind: NewKind,
        type_: JavaType,
        dimensions: Vec<Expr>,
        /// Element values when the array is built with an inline initializer,
        /// i.e. `new Foo[]{a, b, c}`.  javac compiles that (and every varargs
        /// call site) to `anewarray` followed by a run of
        /// `dup; iconst_<i>; <value>; aastore`, which the simulator folds back
        /// into this field.  `None` means a plain sized allocation.
        initializer: Option<Vec<Expr>>,
    },

    // ── object creation ───────────────────────────────────────────────
    New {
        class_name: String,
        args: Vec<Expr>,
        descriptor: String,
    },

    // ── assignment ────────────────────────────────────────────────────
    Assign {
        lhs: Box<Expr>,
        rhs: Box<Expr>,
    },

    // ── stack / control helpers ───────────────────────────────────────
    /// iinc implemented as compound assignment: local += const
    IInc {
        slot: u16,
        delta: i16,
        name: Option<String>,
    },
    /// monitorenter / monitorexit
    Monitor {
        enter: bool,
        object: Box<Expr>,
    },
    /// athrow
    Throw(Box<Expr>),
    /// ireturn / lreturn / freturn / dreturn / areturn / return
    Return(Option<Box<Expr>>),

    /// Placeholder for an expression that couldn't be lifted.
    Opaque {
        opcode: u8,
        offset: u32,
    },
}

impl Expr {
    /// Visit children before their parent without copying the expression tree.
    pub fn visit(&self, visitor: &mut impl FnMut(&Expr)) {
        match self {
            Self::BinOp(_, left, right)
            | Self::Assign {
                lhs: left,
                rhs: right,
            }
            | Self::Coalesce {
                value: left,
                fallback: right,
            } => {
                left.visit(visitor);
                right.visit(visitor);
            }
            Self::UnOp(_, value)
            | Self::Cast(_, _, value)
            | Self::InstanceOf(value, _)
            | Self::ArrayLength(value)
            | Self::Throw(value)
            | Self::Monitor { object: value, .. } => value.visit(visitor),
            Self::Ternary {
                cond,
                then_expr,
                else_expr,
            } => {
                if let TernaryCondition::Expression(cond) = cond {
                    cond.visit(visitor);
                }
                then_expr.visit(visitor);
                else_expr.visit(visitor);
            }
            Self::SwitchExpression { selector, arms } => {
                selector.visit(visitor);
                for (_, value) in arms {
                    value.visit(visitor);
                }
            }
            Self::Field { object, value, .. } => {
                for value in object.iter().chain(value.iter()) {
                    value.visit(visitor);
                }
            }
            Self::Invoke { object, args, .. } => {
                if let Some(object) = object {
                    object.visit(visitor);
                }
                for arg in args {
                    arg.visit(visitor);
                }
            }
            Self::InvokeDynamic { args, .. } | Self::New { args, .. } => {
                for arg in args {
                    arg.visit(visitor);
                }
            }
            Self::ArrayLoad { array, index, .. } => {
                array.visit(visitor);
                index.visit(visitor);
            }
            Self::ArrayStore {
                array,
                index,
                value,
            } => {
                array.visit(visitor);
                index.visit(visitor);
                value.visit(visitor);
            }
            Self::NewArray {
                dimensions,
                initializer,
                ..
            } => {
                for value in dimensions.iter().chain(initializer.iter().flatten()) {
                    value.visit(visitor);
                }
            }
            Self::Return(Some(value)) => value.visit(visitor),
            Self::Const(_)
            | Self::LocalVar(_)
            | Self::Null
            | Self::This(_)
            | Self::Name(_)
            | Self::IInc { .. }
            | Self::Return(None)
            | Self::Opaque { .. } => {}
        }
        visitor(self);
    }

    /// Rewrite children before their parent, preserving expression structure.
    pub fn visit_mut(&mut self, visitor: &mut impl FnMut(&mut Expr)) {
        match self {
            Self::BinOp(_, left, right)
            | Self::Assign {
                lhs: left,
                rhs: right,
            }
            | Self::Coalesce {
                value: left,
                fallback: right,
            } => {
                left.visit_mut(visitor);
                right.visit_mut(visitor);
            }
            Self::UnOp(_, value)
            | Self::Cast(_, _, value)
            | Self::InstanceOf(value, _)
            | Self::ArrayLength(value)
            | Self::Throw(value)
            | Self::Monitor { object: value, .. } => {
                value.visit_mut(visitor);
            }
            Self::Ternary {
                cond,
                then_expr,
                else_expr,
            } => {
                if let TernaryCondition::Expression(cond) = cond {
                    cond.visit_mut(visitor);
                }
                then_expr.visit_mut(visitor);
                else_expr.visit_mut(visitor);
            }
            Self::SwitchExpression { selector, arms } => {
                selector.visit_mut(visitor);
                for (_, value) in arms {
                    value.visit_mut(visitor);
                }
            }
            Self::Field { object, value, .. } => {
                for value in object.iter_mut().chain(value.iter_mut()) {
                    value.visit_mut(visitor);
                }
            }
            Self::Invoke { object, args, .. } => {
                if let Some(object) = object {
                    object.visit_mut(visitor);
                }
                for arg in args {
                    arg.visit_mut(visitor);
                }
            }
            Self::InvokeDynamic { args, .. } | Self::New { args, .. } => {
                for arg in args {
                    arg.visit_mut(visitor);
                }
            }
            Self::ArrayLoad { array, index, .. } => {
                array.visit_mut(visitor);
                index.visit_mut(visitor);
            }
            Self::ArrayStore {
                array,
                index,
                value,
            } => {
                array.visit_mut(visitor);
                index.visit_mut(visitor);
                value.visit_mut(visitor);
            }
            Self::NewArray {
                dimensions,
                initializer,
                ..
            } => {
                for value in dimensions
                    .iter_mut()
                    .chain(initializer.iter_mut().flatten())
                {
                    value.visit_mut(visitor);
                }
            }
            Self::Return(Some(value)) => value.visit_mut(visitor),
            Self::Const(_)
            | Self::LocalVar(_)
            | Self::Null
            | Self::This(_)
            | Self::Name(_)
            | Self::IInc { .. }
            | Self::Return(None)
            | Self::Opaque { .. } => {}
        }
        visitor(self);
    }

    /// Java precedence for parenthesisation decisions.
    pub fn precedence(&self) -> u8 {
        match self {
            Expr::Const(_) | Expr::LocalVar(_) | Expr::Null | Expr::This(_) | Expr::Name(_) => 0,
            Expr::UnOp(_, _) => 1,
            Expr::BinOp(op, _, _) => op.precedence(),
            Expr::Cast(_, _, _) => 1,
            Expr::InstanceOf(_, _) => 6,
            Expr::Ternary { .. } | Expr::SwitchExpression { .. } | Expr::Coalesce { .. } => 13,
            Expr::Invoke { .. } | Expr::Field { .. } => 0,
            Expr::New { .. } | Expr::NewArray { .. } => 0,
            Expr::Assign { .. } => 14,
            _ => 0,
        }
    }

    /// True if this expression has side effects (relevant for emission order).
    pub fn has_side_effects(&self) -> bool {
        matches!(
            self,
            Expr::Invoke { .. }
                | Expr::InvokeDynamic { .. }
                | Expr::New { .. }
                | Expr::NewArray { .. }
                | Expr::Field {
                    dir: FieldDir::Put,
                    ..
                }
                | Expr::ArrayStore { .. }
                | Expr::Assign { .. }
                | Expr::IInc { .. }
                | Expr::Monitor { .. }
                | Expr::Throw(_)
                | Expr::Return(_)
        )
    }
}

// ── ConstExpr ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConstExpr {
    pub value: ConstValue,
    pub ty: JavaType,
}

#[derive(Debug, Clone)]
pub enum ConstValue {
    Int(i32),
    Long(i64),
    Float(f32),
    Double(f64),
    StringRef(Arc<str>),
    ClassRef(Arc<str>), // "Foo.class"
    Null,
}

// IR equality must be reflexive for dataflow convergence. JVM floating-point
// constants also distinguish signed zero and preserve NaN payloads.
impl PartialEq for ConstValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Int(left), Self::Int(right)) => left == right,
            (Self::Long(left), Self::Long(right)) => left == right,
            (Self::Float(left), Self::Float(right)) => left.to_bits() == right.to_bits(),
            (Self::Double(left), Self::Double(right)) => left.to_bits() == right.to_bits(),
            (Self::StringRef(left), Self::StringRef(right))
            | (Self::ClassRef(left), Self::ClassRef(right)) => left == right,
            (Self::Null, Self::Null) => true,
            _ => false,
        }
    }
}

impl Eq for ConstValue {}

// ── LocalVarExpr ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalVarExpr {
    /// Method-local identity, assigned by the stack or register frontend.
    pub slot: u16,
    /// Inferred or declared type.
    pub ty: JavaType,
    /// Source or debug name, if available.
    pub name: Option<String>,
}
