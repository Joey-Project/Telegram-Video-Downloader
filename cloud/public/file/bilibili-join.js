export const MAX_BILIBILI_JOIN_ITEMS = 500;

const ROOT_BINDING_PATTERN = /^v[12]:[0-9a-f]{64}(?![\s\S])/u;
const BVID_PATTERN = /^BV([0-9A-Za-z]{10})$/u;
const STABLE_BVID_PATTERN = /^bvid:(BV[0-9A-Za-z]{10})(?::|$)/iu;
// Match desktop validation for Matroska timecode rounding and AAC preroll.
const MAX_JOIN_LEADING_OFFSET_US = 50_000;
const MAX_JOIN_BOUNDARY_DELTA_US = 2_000;
const MAX_JOIN_DURATION_US = 7 * 24 * 60 * 60 * 1_000_000;

function bvidFromSourceId(value) {
  if (typeof value !== "string") return null;
  const direct = BVID_PATTERN.exec(value);
  if (direct) return `BV${direct[1]}`;
  const stable = STABLE_BVID_PATTERN.exec(value);
  return stable ? `BV${stable[1].slice(2)}` : null;
}

export function bilibiliBvidForItem(item) {
  const values = Array.isArray(item?.source_ids) ? item.source_ids : [];
  const bvids = new Set(values.map(bvidFromSourceId).filter((value) => value !== null));
  return bvids.size === 1 ? [...bvids][0] : null;
}

export function verifiedJoinedParts(item) {
  const parts = item?.joined_parts;
  if (!Array.isArray(parts) || parts.length < 2 || parts.length > MAX_BILIBILI_JOIN_ITEMS) return [];
  const cids = new Set();
  let previousEndUs = 0;
  for (const [index, part] of parts.entries()) {
    if (!part || typeof part !== "object" || Array.isArray(part)
        || Object.keys(part).some((key) => !["cid", "page", "start_us", "end_us"].includes(key))
        || !["cid", "page", "start_us", "end_us"].every((key) => Object.hasOwn(part, key))
        || !Number.isSafeInteger(part.cid) || part.cid <= 0
        || part.page !== index + 1
        || !Number.isSafeInteger(part.start_us) || part.start_us < 0
        || (index === 0
          ? part.start_us > MAX_JOIN_LEADING_OFFSET_US
          : Math.abs(part.start_us - previousEndUs) > MAX_JOIN_BOUNDARY_DELTA_US)
        || !Number.isSafeInteger(part.end_us) || part.end_us <= part.start_us
        || part.end_us > MAX_JOIN_DURATION_US || cids.has(part.cid)) return [];
    cids.add(part.cid);
    previousEndUs = part.end_us;
  }
  return parts.map((part) => ({
    cid: part.cid,
    page: part.page,
    start_us: part.start_us,
    end_us: part.end_us,
  }));
}

function itemCids(item) {
  const cids = new Set();
  for (const value of Array.isArray(item?.source_ids) ? item.source_ids : []) {
    if (typeof value !== "string") continue;
    const match = /^cid([1-9]\d{0,19})$/iu.exec(value);
    if (!match) continue;
    const cid = Number(match[1]);
    if (Number.isSafeInteger(cid) && cid > 0) cids.add(cid);
  }
  return cids;
}

export function collapseJoinedBilibiliPartRows(filteredItems, allItems, expandedItemIds = new Set(), collapsedItemIds = new Set()) {
  const rows = Array.isArray(allItems) ? allItems : [];
  const presentPartRows = new Map();
  for (const item of rows) {
    if (String(item?.presence ?? "unknown").toLowerCase() !== "present") continue;
    const bvid = bilibiliBvidForItem(item);
    if (!bvid) continue;
    for (const cid of itemCids(item)) {
      const key = `${bvid}\u0000${cid}`;
      const matches = presentPartRows.get(key) ?? [];
      matches.push(item);
      presentPartRows.set(key, matches);
    }
  }
  const candidates = [];
  for (const joinedItem of rows) {
    const parts = verifiedJoinedParts(joinedItem);
    const bvid = bilibiliBvidForItem(joinedItem);
    if (parts.length === 0 || !bvid || String(joinedItem?.presence ?? "unknown").toLowerCase() !== "present") continue;
    const originals = [];
    let complete = true;
    for (const part of parts) {
      const matches = (presentPartRows.get(`${bvid}\u0000${part.cid}`) ?? [])
        .filter((candidate) => String(candidate?.id ?? "") !== String(joinedItem.id ?? ""));
      if (matches.length !== 1) {
        complete = false;
        break;
      }
      originals.push(matches[0]);
    }
    if (complete) candidates.push({ joinedItem, originals });
  }

  const ownerCount = new Map();
  for (const candidate of candidates) {
    for (const original of candidate.originals) {
      const itemId = String(original?.id ?? "");
      ownerCount.set(itemId, (ownerCount.get(itemId) ?? 0) + 1);
    }
  }
  const groups = candidates.filter((candidate) => candidate.originals.every((original) => ownerCount.get(String(original?.id ?? "")) === 1));
  const groupsByJoinedId = new Map(groups.map((group) => [String(group.joinedItem.id), group]));
  const groupsByPartId = new Map();
  for (const group of groups) {
    for (const original of group.originals) groupsByPartId.set(String(original.id), group);
  }
  const filtered = Array.isArray(filteredItems) ? filteredItems : [];
  const filteredIds = new Set(filtered.map((item) => String(item?.id ?? "")));
  const addedJoinedIds = new Set();
  const result = [];
  for (const item of filtered) {
    const itemId = String(item?.id ?? "");
    const group = groupsByJoinedId.get(itemId) ?? groupsByPartId.get(itemId);
    if (!group) {
      result.push(item);
      continue;
    }
    const joinedId = String(group.joinedItem.id);
    if (addedJoinedIds.has(joinedId)) continue;
    addedJoinedIds.add(joinedId);
    const matchedOriginal = groupsByPartId.has(itemId);
    const matchingOriginalCount = group.originals.filter((original) => filteredIds.has(String(original?.id ?? ""))).length;
    const shouldExpand = expandedItemIds instanceof Set && expandedItemIds.has(joinedId)
      || !(collapsedItemIds instanceof Set && collapsedItemIds.has(joinedId))
        && matchedOriginal && !filteredIds.has(joinedId);
    result.push({
      ...group.joinedItem,
      joined_originals: shouldExpand ? group.originals : [],
      joined_original_count: group.originals.length,
      joined_match_count: matchingOriginalCount,
      joined_expanded: shouldExpand,
    });
  }
  return result;
}

function validOpaqueItemId(value) {
  return typeof value === "string" && value.length > 0 && value.trim() === value
    && new TextEncoder().encode(value).byteLength <= 128
    && !/[\u0000-\u001f\u007f]/u.test(value);
}

export function inspectBilibiliJoinSelection(items, itemIds) {
  if (!Array.isArray(itemIds) || itemIds.length === 0) {
    return { ok: false, bvid: null, item_ids: [], reason: "Select at least one present Bilibili video." };
  }
  if (itemIds.length > MAX_BILIBILI_JOIN_ITEMS) {
    return {
      ok: false,
      bvid: null,
      item_ids: [],
      reason: `A Bilibili join accepts at most ${MAX_BILIBILI_JOIN_ITEMS} selected items. Deselect some items and try again.`,
    };
  }
  if (itemIds.some((itemId) => !validOpaqueItemId(itemId)) || new Set(itemIds).size !== itemIds.length) {
    return { ok: false, bvid: null, item_ids: [], reason: "The selected item IDs are invalid. Refresh the library and select the videos again." };
  }
  const rows = Array.isArray(items) ? items : [];
  const selected = [];
  for (const itemId of itemIds) {
    const matches = rows.filter((item) => String(item?.id ?? "") === itemId);
    if (matches.length !== 1 || String(matches[0]?.presence ?? "unknown").toLowerCase() !== "present") {
      return { ok: false, bvid: null, item_ids: [], reason: "A selected item is missing or no longer present. Refresh the library and select again." };
    }
    if (verifiedJoinedParts(matches[0]).length) {
      return { ok: false, bvid: null, item_ids: [], reason: "Select the original parts to join them." };
    }
    const bvid = bilibiliBvidForItem(matches[0]);
    if (!bvid) {
      return { ok: false, bvid: null, item_ids: [], reason: "Every selected item must have one verified Bilibili BV source ID." };
    }
    selected.push({ item_id: itemId, bvid });
  }
  const bvid = selected[0]?.bvid ?? null;
  if (selected.some((entry) => entry.bvid !== bvid)) {
    return { ok: false, bvid: null, item_ids: [], reason: "Select parts from one Bilibili video and one library." };
  }
  return { ok: true, bvid, item_ids: selected.map((entry) => entry.item_id), reason: "" };
}

export function buildBilibiliJoinPayload({ libraryId, rootBinding, items, itemIds } = {}) {
  if (typeof libraryId !== "string" || !libraryId || libraryId.trim() !== libraryId || libraryId.length > 128
      || /[\u0000-\u001f\u007f]/u.test(libraryId)
      || typeof rootBinding !== "string" || !ROOT_BINDING_PATTERN.test(rootBinding)) return null;
  const selection = inspectBilibiliJoinSelection(items, itemIds);
  if (!selection.ok) return null;
  return {
    library_id: libraryId,
    root_binding: rootBinding,
    item_ids: selection.item_ids,
  };
}
