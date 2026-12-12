//! 任意输入都不能让 JSP 的结构切分或路径解析 panic，且切分出来的区间必须自洽。
//!
//! 运行：`cargo +nightly fuzz run jsp`

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // 按页面声明的编码解码：GBK / UTF-8 / 乱码都不能 panic
    let decoded = jsp::decode_page(data);
    // 非 UTF-8 的输入到这里就没有更多可验证的了
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    // 解码本身必须确定：同样的字节永远得到同样的字符串
    assert_eq!(jsp::decode_page(data), decoded);

    let regions = jsp::scan(text);
    let mut previous_end = 0;
    for region in &regions {
        assert!(region.range.start <= region.inner.start, "{region:?}");
        assert!(region.inner.end <= region.range.end, "{region:?}");
        assert!(region.range.end <= text.len(), "{region:?}");
        assert!(text.is_char_boundary(region.range.start), "{region:?}");
        assert!(text.is_char_boundary(region.range.end), "{region:?}");
        // 按 range.start 递增，且互不重叠
        assert!(previous_end <= region.range.start, "{region:?}");
        previous_end = region.range.end;
    }
    // 同样的输入必须得到同样的结果：不允许依赖内部可变状态或未初始化的东西
    assert_eq!(jsp::scan(text), regions);

    for literal in jsp::url_literals(text, &regions) {
        assert!(literal.value.start <= literal.path.start, "{literal:?}");
        assert!(literal.path.end <= literal.value.end, "{literal:?}");
        assert!(literal.value.end <= text.len(), "{literal:?}");
        assert!(text.is_char_boundary(literal.path.start), "{literal:?}");
        assert!(text.is_char_boundary(literal.path.end), "{literal:?}");
        // 只有以 `/` 开头的字面段才算工程路径
        assert!(text[literal.path.clone()].starts_with('/'), "{literal:?}");
    }

    for target in jsp::include_targets(text, &regions) {
        assert!(target.value.end <= text.len(), "{target:?}");
        assert!(text.is_char_boundary(target.value.start), "{target:?}");
        assert!(text.is_char_boundary(target.value.end), "{target:?}");
    }

    // 这两条只是不能 panic
    let _ = jsp::static_includes(text, &regions);
    let _ = jsp::runtime_includes(text, &regions);
});
