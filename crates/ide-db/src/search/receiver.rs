//! 查找方法的引用时，不推断方法体就排除一部分同名的调用。
//!
//! 推断以整个方法体为单位，而同名的调用大多属于不相干的类。这里只看接收者声明的类型：那个类
//! （连同父类型）里的同名方法都和目标无关，这处就不会是引用。只有名字的来源唯一、类型不靠实参
//! 就能确定时才下结论，其余（`var`、返回类型不同的重载、静态导入等）一律交给推断。
//! 不看实参个数：参数个数对不上的调用仍然要能找到，改签名时正需要它们。

use base_db::{Db, SourceFile};
use hir::{
    all_super_tys, field_flags, file_scope, inherited_field, is_accessible, lookup_field,
    lookup_methods, lower_type, method_data, method_flags, methods_named, resolve_simple_type,
    this_ty, ClassId, Definition, GenericOwner, InheritedField, MethodCandidate, MethodId,
    Platform, Semantics, Ty, TypeNs, Visibility,
};
use rustc_hash::FxHashMap;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode,
};

use super::{is_library_file, Target};

pub(super) struct ReceiverFilter<'a> {
    db: &'a dyn Db,
    file: SourceFile,
    platform: Platform,
    /// 紧凑源文件的隐式类
    implicit: Option<ClassId>,
    name: &'a str,
    target: &'a Target,
    /// 类里（含继承来的）有没有算作目标的方法
    classes: FxHashMap<ClassId, bool>,
    /// 最近一次查过的成员，和其中声明的变量（含局部类的字段）
    variables: Option<(SyntaxNode, FxHashMap<String, Vec<SyntaxNode>>)>,
}

/// 一处简单名对应的局部变量。
enum Local {
    None,
    Typed(ast::Type),
    Unsure,
}

impl<'a> ReceiverFilter<'a> {
    /// 目标不是方法，或者一处也排除不了时为 `None`。
    pub(super) fn new(
        sema: &Semantics<'a>,
        db: &'a dyn Db,
        file: SourceFile,
        target: &'a Target,
        name: &'a str,
    ) -> Option<Self> {
        // 库源码可能和 class 文件的版本不同，推断用的签名不一定是源码里写的
        if !matches!(target.def, Definition::Method(_)) || is_library_file(db, file) {
            return None;
        }
        let mut res = Self {
            db,
            file,
            platform: Platform::of_file(db, file),
            implicit: sema.implicit_class(file),
            name,
            target,
            classes: FxHashMap::default(),
            variables: None,
        };
        // 和 `Object` 的方法在同一条覆写链上时，每个类都有它
        match Ty::object(db, res.platform) {
            Ty::Class(object, _) if res.has_target(object) => None,
            _ => Some(res),
        }
    }

    /// `false` 表示这个名字肯定不指向目标。
    pub(super) fn may_refer(&mut self, sema: &Semantics<'_>, name_ref: &ast::NameRef) -> bool {
        self.receiver_classes(sema, name_ref)
            .is_none_or(|classes| classes.into_iter().any(|class| self.has_target(class)))
    }

    /// 到哪些类里找这个方法；说不准时为 `None`。
    fn receiver_classes(
        &mut self,
        sema: &Semantics<'_>,
        name_ref: &ast::NameRef,
    ) -> Option<Vec<ClassId>> {
        let parent = name_ref.syntax().parent()?;
        let enclosing = self.enclosing_classes(sema, name_ref.syntax())?;
        let ty = if let Some(call) = ast::MethodCall::cast(parent.clone()) {
            match call.receiver() {
                Some(receiver) => self.expr_ty(sema, &enclosing, &receiver, 0)?,
                None => return (!self.may_import(self.name)).then_some(enclosing),
            }
        } else {
            let method_ref = ast::MethodRef::cast(parent)?;
            match (method_ref.receiver_expr(), method_ref.receiver_type()) {
                (Some(receiver), None) => self.expr_ty(sema, &enclosing, &receiver, 0)?,
                (None, Some(ty)) => sema.resolve_type(self.file, &ty),
                _ => return None,
            }
        };
        match ty {
            Ty::Class(class, _) => Some(vec![class]),
            _ => None,
        }
    }

    fn has_target(&mut self, class: ClassId) -> bool {
        if let Some(&known) = self.classes.get(&class) {
            return known;
        }
        let db = self.db;
        // 和推断查找成员时走的是同一组父类型
        let known = all_super_tys(db, self.platform, &Ty::class(class))
            .iter()
            .filter_map(Ty::as_class)
            .any(|class| {
                methods_named(db, class, self.name).iter().any(|&idx| {
                    self.target
                        .matches(db, &Definition::Method(MethodId { class, idx }))
                })
            });
        self.classes.insert(class, known);
        known
    }

    fn may_import(&self, name: &str) -> bool {
        file_scope(self.db, self.file)
            .static_imports()
            .any(|import| {
                import.is_on_demand || import.segments.last().is_some_and(|last| last == name)
            })
    }

    /// 外围各层类，由内到外；有一层认不出来（`outer.new Inner() {}` 等）时为 `None`。
    fn enclosing_classes(&self, sema: &Semantics<'_>, node: &SyntaxNode) -> Option<Vec<ClassId>> {
        let mut res = Vec::new();
        for ancestor in node.ancestors() {
            let class = if ancestor.kind() == SyntaxKind::CLASS_BODY {
                if ancestor
                    .parent()
                    .is_some_and(|p| ast::TypeDecl::can_cast(p.kind()))
                {
                    continue;
                }
                sema.anonymous_class_of_body(self.file, &ancestor)?
            } else if let Some(decl) = ast::TypeDecl::cast(ancestor) {
                sema.class_of_decl(self.file, &decl)
                    .or_else(|| sema.local_class_of_decl(self.file, &decl))?
            } else {
                continue;
            };
            res.push(class);
        }
        res.extend(self.implicit);
        (!res.is_empty()).then_some(res)
    }

    /// 表达式的类型，类名作限定符时是那个类；说不准，或者不是类时为 `None`。
    fn expr_ty(
        &mut self,
        sema: &Semantics<'_>,
        enclosing: &[ClassId],
        expr: &ast::Expr,
        depth: u32,
    ) -> Option<Ty> {
        // 很长的链式调用里每一环都可能同名，不能每次都从头走一遍
        if depth > 8 {
            return None;
        }
        let db = self.db;
        let ty = match expr {
            ast::Expr::NameExpr(it) => self.name_ty(sema, enclosing, &it.name_ref()?)?,
            ast::Expr::ThisExpr(it) if it.qualifier().is_none() => this_ty(db, *enclosing.first()?),
            ast::Expr::ParenExpr(it) => self.expr_ty(sema, enclosing, &it.expr()?, depth + 1)?,
            // 往下还要取成员的类型时，菱形的类型实参得靠推断
            ast::Expr::NewExpr(it)
                if depth == 0 && it.qualifier().is_none() && it.body().is_none() =>
            {
                sema.resolve_type(self.file, &it.ty()?)
            }
            ast::Expr::FieldAccess(it) => {
                let owner = self.expr_ty(sema, enclosing, &it.receiver()?, depth + 1)?;
                let field = lookup_field(db, self.platform, &owner, &it.name_ref()?.text())?;
                // 访问不到的字段让位给同名的成员类型
                let flags = field_flags(db, field.id)?;
                enclosing
                    .iter()
                    .all(|&from| is_accessible(db, flags, field.id.class, Some(from)))
                    .then_some(field.ty)?
            }
            ast::Expr::MethodCall(it) => {
                let name = it.name_ref()?.text();
                let methods = match it.receiver() {
                    // `getClass()` 的返回类型跟着接收者变（JLS §4.3.2）
                    _ if name == "getClass" => return None,
                    Some(receiver) => {
                        let owner = self.expr_ty(sema, enclosing, &receiver, depth + 1)?;
                        lookup_methods(db, self.platform, &owner, &name)
                    }
                    None if self.may_import(&name) => return None,
                    None => self.enclosing_methods(enclosing, &name)?,
                };
                self.return_ty(&methods, depth)?
            }
            _ => return None,
        };
        matches!(ty, Ty::Class(..)).then_some(ty)
    }

    /// 不带限定的调用在由内到外第一个有这个名字的方法的类里找。里面有继承不到的方法时说不准。
    fn enclosing_methods(&self, enclosing: &[ClassId], name: &str) -> Option<Vec<MethodCandidate>> {
        let db = self.db;
        enclosing.iter().find_map(|&class| {
            let found = lookup_methods(db, self.platform, &this_ty(db, class), name);
            if found.is_empty() {
                return None;
            }
            let inherited = found.iter().all(|method| {
                let visibility = method_flags(db, method.id).map(|flags| flags.visibility());
                method.id.class == class
                    || !matches!(visibility, Some(Visibility::Private | Visibility::Package))
            });
            Some(inherited.then_some(found))
        })?
    }

    /// 不管选中哪个重载、传什么实参都一样的返回类型。`depth` 为 0 时只用到它是哪个类。
    fn return_ty(&self, methods: &[MethodCandidate], depth: u32) -> Option<Ty> {
        let mut res = None;
        for method in methods {
            let ty = method.ret_ty(self.db, self.platform);
            if depth > 0 {
                let has_params = !method_data(self.db, method.id)?.params.is_empty();
                // 实参要做未经检查的转换时，返回类型会被擦除（JLS §15.12.2.6）
                let erasable = has_params && matches!(&ty, Ty::Class(_, args) if !args.is_empty());
                if erasable || ty.mentions_params_of(GenericOwner::Method(method.id)) {
                    return None;
                }
            }
            if res.as_ref().is_some_and(|res| *res != ty) {
                return None;
            }
            res = Some(ty);
        }
        res
    }

    fn name_ty(
        &mut self,
        sema: &Semantics<'_>,
        enclosing: &[ClassId],
        name_ref: &ast::NameRef,
    ) -> Option<Ty> {
        let db = self.db;
        let name = name_ref.text();
        match self.local(name_ref) {
            Local::Unsure => return None,
            Local::Typed(ty) => {
                if lower_type(&ty).is_var() {
                    return None;
                }
                let ty = sema.resolve_type(self.file, &ty);
                let lombok = matches!(ty, Ty::Class(class, _)
                    if matches!(class.binary_name(db).as_str(), "lombok/val" | "lombok/var"));
                return (!lombok).then_some(ty);
            }
            Local::None => {}
        }
        for &class in enclosing {
            match inherited_field(db, self.platform, &this_ty(db, class), &name) {
                InheritedField::One(field) => return Some(field.ty),
                InheritedField::Ambiguous => return None,
                InheritedField::None => {}
            }
        }
        if self.may_import(&name) {
            return None;
        }
        match resolve_simple_type(db, &sema.type_scope(self.file, name_ref.syntax()), &name)? {
            TypeNs::Class(class) => Some(Ty::class(class)),
            TypeNs::TypeParam(_) => None,
        }
    }

    fn local(&mut self, name_ref: &ast::NameRef) -> Local {
        let node = name_ref.syntax();
        let Some(member) = node
            .ancestors()
            .filter(|n| Semantics::is_body_candidate(n.kind()))
            .last()
        else {
            return Local::None;
        };
        if self.variables.as_ref().is_none_or(|(at, _)| *at != member) {
            let variables = variables(&member);
            self.variables = Some((member, variables));
        }
        let (_, variables) = self.variables.as_ref().unwrap();
        let mut res = Local::None;
        let declarations = variables
            .get(name_ref.text().as_str())
            .map_or(&[][..], Vec::as_slice);
        // 同名的声明很多时，逐个看不如直接推断
        if declarations.len() > 8 {
            return Local::Unsure;
        }
        for declaration in declarations {
            match visible_local(declaration, node) {
                // 里层的声明在后面
                Local::Typed(ty) => res = Local::Typed(ty),
                Local::Unsure => return Local::Unsure,
                Local::None => {}
            }
        }
        res
    }
}

/// 名字节点 `name` 声明的变量在 `node` 处是否可见。模式变量、资源、局部类的字段等作用域另有规则的
/// 一律算说不准。数组变量会给出元素类型，但数组上只有 `Object` 的方法，不影响结论。
fn visible_local(name: &SyntaxNode, node: &SyntaxNode) -> Local {
    let Some(parent) = name.parent() else {
        return Local::Unsure;
    };
    let (ty, scope) = if let Some(param) = ast::Param::cast(parent.clone()) {
        let list = parent.parent();
        let scope = parent.ancestors().skip(1).find(|n| {
            matches!(
                n.kind(),
                SyntaxKind::METHOD_DECL
                    | SyntaxKind::CONSTRUCTOR_DECL
                    | SyntaxKind::LAMBDA_EXPR
                    | SyntaxKind::CATCH_CLAUSE
                    | SyntaxKind::FOREACH_STMT
            ) || ast::TypeDecl::can_cast(n.kind())
        });
        let scope = match scope {
            Some(scope) if ast::TypeDecl::can_cast(scope.kind()) => return Local::Unsure,
            // 循环变量在被遍历的表达式里还不可见
            Some(scope) => match ast::ForeachStmt::cast(scope.clone()) {
                Some(foreach) => foreach.body().map(|body| body.syntax().clone()),
                None => Some(scope),
            },
            None => None,
        };
        // 接收者形参（`Foo this`）没有名字，后面形参的下标因此对不上
        let unnamed = list
            .into_iter()
            .flat_map(|list| list.children().filter_map(ast::Param::cast))
            .any(|param| param.name().is_none());
        (param.ty().filter(|_| !unnamed), scope)
    } else if parent.kind() == SyntaxKind::VARIABLE_DECLARATOR {
        let Some(declaration) = parent.parent() else {
            return Local::Unsure;
        };
        let scope = match declaration.parent() {
            _ if declaration.kind() != SyntaxKind::LOCAL_VAR_DECL => None,
            Some(block) if block.kind() == SyntaxKind::BLOCK => Some(block),
            Some(init) if init.kind() == SyntaxKind::FOR_INIT => init.parent(),
            _ => None,
        };
        let ty = declaration.children().find_map(ast::Type::cast);
        (ty, scope)
    } else {
        return Local::Unsure;
    };
    let Some(scope) = scope else {
        return Local::Unsure;
    };
    // 推断先算初始化式，再登记变量
    if parent.text_range().end() > node.text_range().start()
        || !scope.text_range().contains_range(node.text_range())
    {
        return Local::None;
    }
    // 中间隔着局部类、匿名类的类体时，它的字段可能盖住这个变量
    let crosses_class = node
        .ancestors()
        .take_while(|n| *n != scope)
        .any(|n| n.kind() == SyntaxKind::CLASS_BODY);
    match ty {
        Some(ty) if !crosses_class && !matches!(ty, ast::Type::UnionType(_)) => Local::Typed(ty),
        _ => Local::Unsure,
    }
}

fn variables(member: &SyntaxNode) -> FxHashMap<String, Vec<SyntaxNode>> {
    let mut res: FxHashMap<String, Vec<SyntaxNode>> = FxHashMap::default();
    // 深度优先遍历绿树，只有声明名字需要带父指针的语法节点。
    // 用显式栈避免深层表达式耗尽调用栈。
    let green = member.green();
    let mut stack = vec![green.children()];
    let mut offset = member.text_range().start();
    while let Some(children) = stack.last_mut() {
        let Some(child) = children.next() else {
            stack.pop();
            continue;
        };
        let syntax::NodeOrToken::Node(node) = child else {
            offset += child.text_len();
            continue;
        };
        stack.push(node.children());
        if SyntaxKind::from_u16(node.kind().0) != SyntaxKind::NAME || node.text_len() == 0.into() {
            continue;
        }
        let range = syntax::TextRange::at(offset, node.text_len());
        let Some(name) = member
            .covering_element(range)
            .ancestors()
            .find_map(ast::Name::cast)
        else {
            continue;
        };
        let declares_variable = name.syntax().parent().is_some_and(|parent| {
            !ast::TypeDecl::can_cast(parent.kind())
                && !matches!(
                    parent.kind(),
                    SyntaxKind::METHOD_DECL
                        | SyntaxKind::CONSTRUCTOR_DECL
                        | SyntaxKind::LABELED_STMT
                        | SyntaxKind::TYPE_PARAM
                )
        });
        if declares_variable {
            res.entry(name.text().to_string())
                .or_default()
                .push(name.syntax().clone());
        }
    }
    res
}
