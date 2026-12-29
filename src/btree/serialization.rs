//! On-page layout of nodes. Integers are little-endian. The first
//! `PAGE_HEADER_SIZE` bytes belong to the page layer and are left zeroed here.
//!
//! ```text
//! leaf:     type u8 | num_keys u16 | next_leaf u64   | entries
//!           entry:    key_len u8 | value_len u16 | key | value
//! internal: type u8 | num_keys u16 | first_child u64 | entries
//!           entry:    key_len u8 | child u64 | key
//! ```
//!
//! Page ID 0 is never a valid child; as `next_leaf` it means "none".

use crate::{
    btree::{
        btree_node::BTreeNode,
        internal_node::InternalNode,
        leaf_node::{LeafEntry, LeafNode},
        node_type::NodeType,
    },
    errors::{DbError, Result},
    page::{PAGE_HEADER_SIZE, PAGE_SIZE, Page, PageId},
};

/// Copies `data` at `offset` and advances it.
fn put(bytes: &mut [u8; PAGE_SIZE], offset: &mut usize, data: &[u8]) -> Result<()> {
    let end = offset
        .checked_add(data.len())
        .ok_or(DbError::PageOverflow)?;

    if end > PAGE_SIZE {
        return Err(DbError::PageOverflow);
    }
    bytes[*offset..end].copy_from_slice(data);
    *offset = end;
    Ok(())
}

/// Reads `len` bytes at `offset` and advances it.
fn get<'a>(bytes: &'a [u8; PAGE_SIZE], offset: &mut usize, len: usize) -> Result<&'a [u8]> {
    let end = offset
        .checked_add(len)
        .ok_or(DbError::InvalidPageData("read past end of page"))?;

    if end > PAGE_SIZE {
        return Err(DbError::InvalidPageData("page data truncated"));
    }

    let data = &bytes[*offset..end];
    *offset = end;

    Ok(data)
}

/// Encodes a leaf, rejecting one that breaks its invariants.
///
/// # Errors
///
/// `PageOverflow` if it does not fit, otherwise `InvalidPageData`.
pub fn serialize_leaf(node: &LeafNode) -> Result<[u8; PAGE_SIZE]> {
    let mut bytes = [0u8; PAGE_SIZE];

    if node.num_keys() != node.entries.len() {
        return Err(DbError::InvalidPageData(
            "leaf: num_keys disagrees with entries",
        ));
    }
    if node
        .entries
        .windows(2)
        .any(|pair| pair[0].key() >= pair[1].key())
    {
        return Err(DbError::InvalidPageData(
            "leaf: keys not strictly increasing",
        ));
    }

    if node.entries.iter().any(|e| e.key().is_empty()) {
        return Err(DbError::InvalidPageData("leaf: empty key"));
    }

    if node.next_leaf() == Some(PageId(0)) {
        return Err(DbError::InvalidPageData("leaf: next_leaf points at page 0"));
    }

    let mut offset = PAGE_HEADER_SIZE;

    put(&mut bytes, &mut offset, &[NodeType::Leaf.to_byte()])?;
    put(
        &mut bytes,
        &mut offset,
        &(node.entries.len() as u16).to_le_bytes(),
    )?;

    match node.next_leaf() {
        Some(page_id) => put(&mut bytes, &mut offset, &page_id.0.to_le_bytes())?,
        None => offset += 8, // Already zero.
    }

    for entry in &node.entries {
        let key_len = u8::try_from(entry.key().len())
            .map_err(|_| DbError::InvalidPageData("leaf: key longer than 255 bytes"))?;
        let value_len = u16::try_from(entry.value().len())
            .map_err(|_| DbError::InvalidPageData("leaf: value longer than 65535 bytes"))?;

        put(&mut bytes, &mut offset, &[key_len])?;
        put(&mut bytes, &mut offset, &value_len.to_le_bytes())?;
        put(&mut bytes, &mut offset, entry.key())?;
        put(&mut bytes, &mut offset, entry.value())?;
    }

    Ok(bytes)
}

/// Decodes a leaf, validating as it goes.
///
/// # Errors
///
/// `InvalidNodeType` if the tag is not a leaf, otherwise `InvalidPageData`.
pub fn deserialize_leaf(bytes: [u8; PAGE_SIZE]) -> Result<LeafNode> {
    let mut offset = PAGE_HEADER_SIZE;

    match NodeType::from_byte(get(&bytes, &mut offset, 1)?[0]) {
        Some(NodeType::Leaf) => {}
        _ => return Err(DbError::InvalidNodeType),
    }

    let num_keys = u16::from_le_bytes(get(&bytes, &mut offset, 2)?.try_into().unwrap());

    let next = u64::from_le_bytes(get(&bytes, &mut offset, 8)?.try_into().unwrap());

    let next_leaf = if next == 0 { None } else { Some(PageId(next)) };

    let mut node = LeafNode::new();
    node.set_next_leaf(next_leaf);

    for _ in 0..num_keys {
        let key_len = get(&bytes, &mut offset, 1)?[0] as usize;

        let value_len =
            u16::from_le_bytes(get(&bytes, &mut offset, 2)?.try_into().unwrap()) as usize;

        if key_len == 0 {
            return Err(DbError::InvalidPageData("leaf: empty key"));
        }

        let key = get(&bytes, &mut offset, key_len)?.to_vec();

        let value = get(&bytes, &mut offset, value_len)?.to_vec();

        // `insert` would sort silently, so check the on-disk order first.
        if node
            .entries
            .last()
            .is_some_and(|previous| previous.key() >= key.as_slice())
        {
            return Err(DbError::InvalidPageData(
                "leaf: keys not strictly increasing",
            ));
        }

        node.insert(LeafEntry::new(key, value))
            .map_err(|_| DbError::InvalidPageData("leaf: entry rejected on load"))?;
    }

    if node.is_overflow() {
        return Err(DbError::InvalidPageData("leaf: overflows page"));
    }

    Ok(node)
}

/// Encodes an internal node, rejecting one that breaks its invariants.
///
/// # Errors
///
/// `PageOverflow` if it does not fit, otherwise `InvalidPageData`.
pub fn serialize_internal(node: &InternalNode) -> Result<[u8; PAGE_SIZE]> {
    let mut bytes = [0u8; PAGE_SIZE];

    let first_child = node
        .first_child()
        .ok_or(DbError::InvalidPageData("internal: missing first child"))?;

    if first_child.0 == 0 {
        return Err(DbError::InvalidPageData("internal: first child is page 0"));
    }
    if node
        .entries()
        .windows(2)
        .any(|pair| pair[0].key >= pair[1].key)
    {
        return Err(DbError::InvalidPageData(
            "internal: separators not strictly increasing",
        ));
    }
    if node.entries().iter().any(|e| e.key.is_empty()) {
        return Err(DbError::InvalidPageData("internal: empty separator"));
    }
    if node.entries().iter().any(|e| e.child.0 == 0) {
        return Err(DbError::InvalidPageData(
            "internal: child pointer to page 0",
        ));
    }

    let mut offset = PAGE_HEADER_SIZE;

    put(&mut bytes, &mut offset, &[NodeType::Internal.to_byte()])?;
    put(
        &mut bytes,
        &mut offset,
        &(node.num_keys() as u16).to_le_bytes(),
    )?;
    put(&mut bytes, &mut offset, &first_child.0.to_le_bytes())?;

    for entry in node.entries() {
        let key_len = u8::try_from(entry.key.len())
            .map_err(|_| DbError::InvalidPageData("internal: separator longer than 255 bytes"))?;

        put(&mut bytes, &mut offset, &[key_len])?;
        put(&mut bytes, &mut offset, &entry.child.0.to_le_bytes())?;
        put(&mut bytes, &mut offset, &entry.key)?;
    }

    Ok(bytes)
}

/// Decodes an internal node, validating as it goes.
///
/// # Errors
///
/// `InvalidNodeType` if the tag is not internal, otherwise `InvalidPageData`.
pub fn deserialize_internal(bytes: [u8; PAGE_SIZE]) -> Result<InternalNode> {
    let mut offset = PAGE_HEADER_SIZE;

    match NodeType::from_byte(get(&bytes, &mut offset, 1)?[0]) {
        Some(NodeType::Internal) => {}
        _ => return Err(DbError::InvalidNodeType),
    }

    let num_keys = u16::from_le_bytes(get(&bytes, &mut offset, 2)?.try_into().unwrap());

    let first_child = u64::from_le_bytes(get(&bytes, &mut offset, 8)?.try_into().unwrap());

    if first_child == 0 {
        return Err(DbError::InvalidPageData("internal: first child is page 0"));
    }

    let mut node = InternalNode::new();
    node.set_first_child(PageId(first_child))
        .map_err(|_| DbError::InvalidPageData("internal: first child rejected on load"))?;

    for _ in 0..num_keys {
        let key_len = get(&bytes, &mut offset, 1)?[0] as usize;

        let child = u64::from_le_bytes(get(&bytes, &mut offset, 8)?.try_into().unwrap());

        if child == 0 {
            return Err(DbError::InvalidPageData(
                "internal: child pointer to page 0",
            ));
        }

        let key = get(&bytes, &mut offset, key_len)?.to_vec();

        node.insert_separator(key, PageId(child))
            .map_err(|_| DbError::InvalidPageData("internal: separator rejected on load"))?;
    }

    if node.is_overflow() {
        return Err(DbError::InvalidPageData("internal: overflows page"));
    }

    Ok(node)
}

/// Builds a page image for `node`.
pub fn node_to_page(page_id: PageId, node: &BTreeNode) -> Result<Page> {
    let serialization = match node {
        BTreeNode::Leaf(leaf) => serialize_leaf(leaf)?,
        BTreeNode::Internal(internal) => serialize_internal(internal)?,
    };

    let mut page = Page::new(page_id);

    page.data_mut().copy_from_slice(&serialization);

    Ok(page)
}

/// Decodes whichever node type the page holds.
pub fn page_to_node(page: &Page) -> Result<BTreeNode> {
    let bytes = page.data();

    match NodeType::from_byte(bytes[PAGE_HEADER_SIZE]) {
        Some(NodeType::Leaf) => Ok(BTreeNode::Leaf(deserialize_leaf(*bytes)?)),
        Some(NodeType::Internal) => Ok(BTreeNode::Internal(deserialize_internal(*bytes)?)),
        None => Err(DbError::InvalidNodeType),
    }
}
