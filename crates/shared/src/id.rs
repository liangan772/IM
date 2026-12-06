use uuid::Uuid;

/// 生成 UUID v7：前 48 位是毫秒时间戳，索引友好，避免随机 UUID 造成的 B-tree 碎片。
#[inline]
pub fn new_id() -> Uuid {
    Uuid::now_v7()
}

/// 把 UUID 渲染成不带连字符的 32 位串，用于对外 ID 或文件名。
pub fn compact(id: &Uuid) -> String {
    id.simple().to_string()
}
