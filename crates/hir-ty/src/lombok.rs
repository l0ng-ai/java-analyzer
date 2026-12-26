//! Lombok 可能往类里加什么。
//!
//! Lombok 的成员在降级时已经合成进 [`hir_def::ClassData`]，这里只回答剩下的问题：查不到某个成员时，会不会是 Lombok 加了、
//! 而我们没有合成的。按成员的种类和名字问。

use hir_def::{class_header, class_source_file, ClassId, Modifiers, LOMBOK_CONSTRUCTORS};

use crate::infer::expr::{annotation_path, has_lombok_annotation, lombok_adds_no_method_like};

/// 除了 [`LOMBOK_CONSTRUCTORS`]，这些注解也生成或改动构造器。
const OTHER_CONSTRUCTORS: &[&str] = &[
    "SuperBuilder",
    "StandardException",
    "UtilityClass",
    "Jacksonized",
];

/// Lombok 有没有可能给 `class` 加构造器。只有类型上的这些注解会加。
pub fn lombok_adds_constructors(db: &dyn base_db::Db, class: ClassId) -> bool {
    // 在 Lombok 自己的包里，注解不用 import，认不出来
    let unnamed = class_source_file(db, class).is_some_and(|file| {
        hir_def::file_scope(db, file)
            .package()
            .split(['.', '/'])
            .next()
            == Some("lombok")
    });
    unnamed
        || LOMBOK_CONSTRUCTORS
            .iter()
            .filter_map(|path| path.rsplit('.').next())
            .chain(OTHER_CONSTRUCTORS.iter().copied())
            .any(|name| has_lombok_annotation(db, class, Some(name)))
}

/// `class` 自己（不含父类型）有没有可能多出名为 `name` 的方法。只问用了 Lombok 的类。
pub fn lombok_may_add_method(db: &dyn base_db::Db, class: ClassId, name: &str) -> bool {
    !lombok_adds_no_method_like(db, class, name)
}

/// Lombok 有没有可能往 `class` 自己（不含父类型）加一个查不到的成员类型或静态工厂方法 `name`：没合成，或者名字取不准。
pub fn lombok_may_add_static(db: &dyn base_db::Db, class: ClassId, name: &str) -> bool {
    !statics_are_known(db, class)
        // `@SuperBuilder` 的构建器实现类没有合成
        || name.ends_with("Impl")
            && class_header(db, class).is_some_and(|data| {
                data.annotations
                    .iter()
                    .any(|a| annotation_path(a).ends_with("SuperBuilder"))
            })
}

fn statics_are_known(db: &dyn base_db::Db, class: ClassId) -> bool {
    // class 文件里的成员是全的，生成的类自己不再带注解
    class_source_file(db, class).is_none()
        || class_header(db, class).is_some_and(|data| {
            data.flags.contains(Modifiers::LOMBOK_KNOWN_STATICS)
                || data.flags.contains(Modifiers::SYNTHETIC)
                || data.flags.contains(Modifiers::IMPLICIT_CLASS)
        })
}
