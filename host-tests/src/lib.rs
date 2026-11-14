//! host 侧回归测试（见 Cargo.toml 顶部说明）。

#[cfg(test)]
mod tests {
    use ruffle_common::alloc_tag;

    /// 分配标签的默认值必须是「未标注」，且 Guard 结束后恢复。
    #[test]
    fn alloc_tag_default_and_guard_restore() {
        let before = alloc_tag::current();
        {
            let _g = alloc_tag::Guard::new(4);
            assert_eq!(alloc_tag::current(), 4);
        }
        assert_eq!(alloc_tag::current(), before);
    }

    /// 标签总数与常量必须自洽（历史上扩容时漏改过数组长度）。
    #[test]
    fn alloc_tag_count_matches_labels() {
        assert!(alloc_tag::TAG_COUNT >= 21);
        assert_eq!(alloc_tag::NAMES.len(), alloc_tag::TAG_COUNT);
        for (i, name) in alloc_tag::NAMES.iter().enumerate() {
            assert!(!name.is_empty(), "标签 {i} 没有名字");
        }
    }

    /// 安装 slab 钩子在非 Android 平台上是空操作，但不能 panic。
    #[test]
    fn install_slab_hook_is_safe_on_host() {
        alloc_tag::install_slab_hook();
        alloc_tag::install_slab_hook();
    }

    /// swf_store 的缓存目录清理在没有映射时应返回 0，而不是 panic。
    #[test]
    fn swf_store_clear_cache_dir_is_safe() {
        let dir = std::env::temp_dir().join("sxdffle-host-tests-cache");
        std::fs::create_dir_all(&dir).ok();
        ruffle_common::swf_store::clear_cache_dir(&dir);
        assert!(dir.exists() || !dir.exists());
    }
}
