//! Resolve JVM members to Kotlin source symbols before expression rendering.

use super::*;
use crate::codegen::render_context::{BlockEntryState, RenderContext as JvmRenderContext};
use crate::ir::stack_sim::{SimResult, SlotInfo};
use crate::kotlin::metadata::{ClassKind, KProperty, MetadataKind};
use std::ops::Deref;

pub(super) struct KotlinRenderContext<'a> {
    jvm: JvmRenderContext<'a>,
    pub group: &'a KotlinGroupContext<'a>,
    pub induction_slots: std::cell::RefCell<std::collections::HashSet<u16>>,
}

impl<'a> Deref for KotlinRenderContext<'a> {
    type Target = JvmRenderContext<'a>;

    fn deref(&self) -> &Self::Target {
        &self.jvm
    }
}

impl<'a> KotlinRenderContext<'a> {
    pub fn new(jvm: JvmRenderContext<'a>, group: &'a KotlinGroupContext<'a>) -> Self {
        Self {
            jvm,
            group,
            induction_slots: Default::default(),
        }
    }

    pub fn with_stack_temporaries(mut self, cfg: &crate::cfg::Cfg) -> Self {
        self.jvm = self.jvm.with_stack_temporaries();
        if !self.jvm.stack_temporaries.is_empty() {
            self.jvm = self.jvm.with_cfg_entries(cfg);
        }
        self.jvm = self.jvm.with_cfg_bindings(cfg);
        self
    }

    pub fn simulate(&self, instructions: &[Instruction], stack: Vec<SlotInfo>) -> SimResult {
        self.normalize(self.jvm.simulate(instructions, stack))
    }

    pub fn simulate_state(
        &self,
        instructions: &[Instruction],
        state: &BlockEntryState,
    ) -> SimResult {
        self.normalize(self.jvm.simulate_state(instructions, state))
    }

    fn normalize(&self, mut result: SimResult) -> SimResult {
        recover_reified_type_test(&mut result);
        for expression in result
            .stmts
            .iter_mut()
            .chain(result.stack_out.iter_mut().map(|slot| &mut slot.expr))
            .chain(result.locals.iter_mut().map(|(_, expr, _)| expr))
        {
            resolve_expression(expression, self.this_class, self.group);
        }
        result.stmts.retain(|expression| {
            !matches!(expression,
            Expr::IInc { slot, .. } if self.induction_slots.borrow().contains(slot))
        });
        result
    }
}

fn recover_reified_type_test(result: &mut SimResult) {
    let type_parameters = result
        .stmts
        .iter()
        .filter_map(|expression| {
            let Expr::Invoke {
                owner, name, args, ..
            } = expression
            else {
                return None;
            };
            if owner != "kotlin/jvm/internal/Intrinsics" || name != "reifiedOperationMarker" {
                return None;
            }
            let [Expr::Const(ConstExpr {
                value: ConstValue::Int(3),
                ..
            }), Expr::Const(ConstExpr {
                value: ConstValue::StringRef(parameter),
                ..
            })] = args.as_slice()
            else {
                return None;
            };
            Some(parameter.clone())
        })
        .collect::<Vec<_>>();
    let [parameter] = type_parameters.as_slice() else {
        return;
    };
    let mut tests = 0;
    for expression in result
        .stmts
        .iter()
        .chain(result.stack_out.iter().map(|slot| &slot.expr))
    {
        expression.visit(&mut |expression| {
            if matches!(expression, Expr::InstanceOf(_, _)) {
                tests += 1;
            }
        });
    }
    if tests == 1 {
        for expression in result
            .stmts
            .iter_mut()
            .chain(result.stack_out.iter_mut().map(|slot| &mut slot.expr))
        {
            expression.visit_mut(&mut |expression| {
                if let Expr::InstanceOf(_, ty) = expression {
                    *ty = crate::types::java_type::JavaType::object(parameter.as_ref());
                }
            });
        }
    }
}

pub(crate) fn resolve_expression(
    expression: &mut Expr,
    current_class: &str,
    group: &KotlinGroupContext<'_>,
) {
    let symbols = SourceSymbols {
        current_class,
        group,
    };
    expression.visit_mut(&mut |expression| symbols.resolve(expression));
}

struct SourceSymbols<'a> {
    current_class: &'a str,
    group: &'a KotlinGroupContext<'a>,
}

impl SourceSymbols<'_> {
    fn resolve(&self, expression: &mut Expr) {
        if let Expr::Invoke {
            owner,
            name,
            descriptor,
            args,
            ..
        } = expression
        {
            if let Ok(signature) = MethodDescriptor::parse(descriptor) {
                for (argument, ty) in args.iter_mut().zip(signature.params) {
                    if matches!(
                        ty,
                        crate::types::java_type::JavaType::CHAR
                            | crate::types::java_type::JavaType::BOOLEAN
                    ) {
                        if let Expr::Const(constant) = argument {
                            constant.ty = ty;
                        }
                    }
                }
            }
            if owner == "kotlin/jvm/internal/Intrinsics" && name == "areEqual" && args.len() == 2 {
                *expression = Expr::BinOp(
                    BinOp::Eq,
                    Box::new(args[0].clone()),
                    Box::new(args[1].clone()),
                );
                return;
            }
        }
        match expression {
            Expr::New {
                class_name,
                descriptor,
                args,
            } => {
                if let Some(object) = crate::kotlin::writer::recover_anonymous_constructor(
                    class_name, descriptor, args, self.group,
                ) {
                    *expression = object;
                }
            }
            Expr::Cast(CastKind::CheckCast, ty, value)
                if ty.class_name.as_deref() == Some("kotlin/jvm/functions/Function0")
                    && matches!(value.as_ref(), Expr::Invoke { args, .. } if args.iter().any(|arg| {
                        matches!(arg, Expr::InvokeDynamic { lambda_body: Some(_), .. })
                    })) =>
            {
                *expression = value.as_ref().clone();
            }
            Expr::Cast(CastKind::CheckCast, ty, value)
                if ty.class_name.as_deref() == Some("java/util/Collection")
                    && matches!(value.as_ref(), Expr::New { class_name, .. } if class_name == "java/util/ArrayList") =>
            {
                *expression = value.as_ref().clone();
            }
            Expr::Field {
                dir: FieldDir::Get,
                owner,
                name,
                descriptor,
                object: None,
                ..
            } => {
                let instance_class = descriptor
                    .strip_prefix('L')
                    .and_then(|ty| ty.strip_suffix(';'));
                if owner == "kotlin/Unit" && name == "INSTANCE" {
                    *expression = Expr::Name("Unit".into());
                    return;
                } else if let Some(class) = instance_class.and_then(|class| {
                    self.group
                        .metadata(class)
                        .and_then(|metadata| metadata.class.as_ref())
                        .map(|metadata| (class, metadata))
                }) {
                    if matches!(
                        class.1.flags.class_kind(),
                        ClassKind::Object | ClassKind::CompanionObject
                    ) {
                        *expression = Expr::Name(kotlin_class_name(class.0));
                        return;
                    }
                }
                *owner = self.source_owner(owner);
            }
            Expr::Field {
                owner,
                object: None,
                ..
            } => *owner = self.source_owner(owner),
            Expr::Invoke {
                owner,
                name,
                descriptor,
                object,
                args,
                ..
            } => {
                if name.ends_with("$default") {
                    if let Some(call) = self.default_call(owner, name, descriptor, args) {
                        *expression = call;
                    }
                    return;
                }
                if let Some((property, setter)) = self.property(owner, name, descriptor) {
                    if setter && args.is_empty() {
                        return;
                    }
                    let value = setter.then(|| Box::new(args[0].clone()));
                    let source_owner = self.source_owner(owner);
                    *expression = Expr::Field {
                        dir: if setter { FieldDir::Put } else { FieldDir::Get },
                        owner: source_owner,
                        name: property.name.clone(),
                        descriptor: descriptor.clone(),
                        object: object.clone(),
                        value,
                    };
                } else if self.is_facade(owner) {
                    let metadata = self.group.metadata(owner).unwrap();
                    let function = metadata.package.as_ref().and_then(|package| {
                        package.functions.iter().find(|function| {
                            function
                                .jvm_signature
                                .as_ref()
                                .and_then(|signature| signature.name.as_deref())
                                .unwrap_or(&function.name)
                                == name
                                && function
                                    .jvm_signature
                                    .as_ref()
                                    .and_then(|signature| signature.descriptor.as_deref())
                                    .is_none_or(|expected| expected == descriptor)
                        })
                    });
                    if let Some(function) = function {
                        if function.receiver_type.is_some() {
                            if args.is_empty() {
                                return;
                            }
                            *object = Some(Box::new(args.remove(0)));
                        }
                        *name = function.name.clone();
                    }
                    *owner = self.source_owner(owner);
                    if object.is_some() {
                        if let Expr::Invoke { kind, .. } = expression {
                            *kind = InvokeKind::Virtual;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn is_facade(&self, owner: &str) -> bool {
        self.group.metadata(owner).is_some_and(|metadata| {
            matches!(
                metadata.kind,
                MetadataKind::FileFacade | MetadataKind::MultiFilePart
            )
        })
    }

    fn default_call(
        &self,
        owner: &str,
        name: &str,
        descriptor: &str,
        args: &[Expr],
    ) -> Option<Expr> {
        let name = name.strip_suffix("$default")?;
        let stub = MethodDescriptor::parse(descriptor).ok()?;
        if args.len() != stub.params.len() {
            return None;
        }
        let metadata = self.group.metadata(owner)?;
        let functions = metadata
            .class
            .as_ref()
            .map(|class| &class.functions)
            .or_else(|| metadata.package.as_ref().map(|package| &package.functions))?;
        let class = self.group.get(owner)?;
        let (function, method) = functions.iter().find_map(|function| {
            let signature = function.jvm_signature.as_ref();
            if signature
                .and_then(|signature| signature.name.as_deref())
                .unwrap_or(&function.name)
                != name
            {
                return None;
            }
            let method = class.methods.iter().find_map(|method| {
                if method.name != name
                    || signature
                        .and_then(|signature| signature.descriptor.as_deref())
                        .is_some_and(|expected| expected != method.descriptor)
                {
                    return None;
                }
                let target = MethodDescriptor::parse(&method.descriptor).ok()?;
                let dispatch = usize::from(!method.is_static());
                let masks = function.value_parameters.len().div_ceil(32);
                // R8 can remove parameters while retaining older metadata.
                // Only reconstruct a default call if the descriptor still has
                // the complete receiver, argument and continuation layout.
                let params = function.value_parameters.len()
                    + usize::from(function.receiver_type.is_some())
                    + usize::from(function.flags.is_suspend());
                let matches = target.params.len() == params
                    && stub.return_type == target.return_type
                    && stub.params.len() == dispatch + target.params.len() + masks + 1
                    && stub.params[dispatch..dispatch + target.params.len()] == target.params
                    && stub.params[dispatch + target.params.len()..stub.params.len() - 1]
                        .iter()
                        .all(|ty| *ty == crate::types::java_type::JavaType::INT);
                matches.then_some(method)
            })?;
            Some((function, method))
        })?;
        let dispatch = usize::from(!method.is_static());
        let extension = usize::from(function.receiver_type.is_some());
        let first_value = dispatch + extension;
        let first_mask = first_value
            + function.value_parameters.len()
            + usize::from(function.flags.is_suspend());
        let mut omitted = false;
        let mut values = Vec::new();
        for (index, parameter) in function.value_parameters.iter().enumerate() {
            let mask = int_constant(args.get(first_mask + index / 32)?)?;
            if mask & (1 << (index % 32)) != 0 {
                omitted = true;
                continue;
            }
            let value = args.get(first_value + index)?.clone();
            values.push(if omitted {
                Expr::Assign {
                    lhs: Box::new(Expr::Name(kotlin_identifier(&parameter.name))),
                    rhs: Box::new(value),
                }
            } else {
                value
            });
        }
        let object = if extension != 0 {
            Some(Box::new(args.get(dispatch)?.clone()))
        } else if dispatch != 0 {
            Some(Box::new(args.first()?.clone()))
        } else {
            None
        };
        Some(Expr::Invoke {
            kind: if object.is_some() {
                InvokeKind::Virtual
            } else {
                InvokeKind::Static
            },
            owner: self.source_owner(owner),
            name: function.name.clone(),
            descriptor: method.descriptor.clone(),
            object,
            args: values,
        })
    }

    fn source_owner(&self, owner: &str) -> String {
        if !self.is_facade(owner) {
            return owner.to_owned();
        }
        let package = owner.rsplit_once('/').map(|(package, _)| package);
        let current = self
            .current_class
            .rsplit_once('/')
            .map(|(package, _)| package);
        if package == current {
            String::new()
        } else {
            package.unwrap_or_default().replace('/', ".")
        }
    }

    fn property(&self, owner: &str, name: &str, descriptor: &str) -> Option<(&KProperty, bool)> {
        let metadata = self.group.metadata(owner)?;
        let properties = metadata
            .class
            .as_ref()
            .map(|class| &class.properties)
            .or_else(|| metadata.package.as_ref().map(|package| &package.properties))?;
        properties.iter().find_map(|property| {
            let signature = property.jvm_signature.as_ref()?;
            let mut chars = property.name.chars();
            let capitalized = format!("{}{}", chars.next()?.to_uppercase(), chars.as_str());
            for (member, fallback, setter) in [
                (
                    signature.getter.as_ref(),
                    format!("get{capitalized}"),
                    false,
                ),
                (signature.setter.as_ref(), format!("set{capitalized}"), true),
            ] {
                let Some(member) = member else {
                    continue;
                };
                if member.name.as_deref().unwrap_or(&fallback) == name
                    && member
                        .descriptor
                        .as_deref()
                        .is_none_or(|expected| expected == descriptor)
                {
                    return Some((property, setter));
                }
            }
            None
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_stub_with_stale_metadata_keeps_its_original_arguments() {
        let mut class=ClassFile::parse(include_bytes!("../../../tests/kotlin_classes/default_arguments/ExtentionFunctionWithOneDefArgKt.class")).unwrap();
        let owner = class.this_class.clone();
        // Simulate an optimizer dropping the two source parameters while
        // preserving the receiver, mask, marker and original metadata.
        let target = class.methods.iter_mut().find(|m| m.name == "foo").unwrap();
        target.descriptor = "(I)I".into();
        let group = KotlinGroupContext::new(std::slice::from_ref(&class));
        let call = Expr::Invoke {
            kind: InvokeKind::Static,
            owner: owner.clone(),
            name: "foo$default".into(),
            descriptor: "(IILjava/lang/Object;)I".into(),
            object: None,
            args: vec![
                Expr::Name("receiver".into()),
                Expr::Name("mask".into()),
                Expr::Null,
            ],
        };
        let mut result = call.clone();
        resolve_expression(&mut result, &owner, &group);
        assert_eq!(result, call);
    }
}
