export interface BilibiliLibraryItem {
  id?: string;
  title?: string;
  relative_path?: string;
  presence?: string;
  source_ids?: unknown;
  joined_parts?: unknown;
  [key: string]: unknown;
}

export interface JoinedBilibiliPart {
  cid: number;
  page: number;
  start_us: number;
  end_us: number;
}

export interface BilibiliJoinSelection {
  ok: boolean;
  bvid: string | null;
  item_ids: string[];
  reason: string;
}

export interface BilibiliJoinPayload {
  library_id: string;
  root_binding: string;
  item_ids: string[];
}

export interface JoinedBilibiliDisplayItem extends BilibiliLibraryItem {
  joined_originals?: BilibiliLibraryItem[];
  joined_original_count?: number;
  joined_match_count?: number;
  joined_expanded?: boolean;
}

export const MAX_BILIBILI_JOIN_ITEMS: 500;

export function bilibiliBvidForItem(item: BilibiliLibraryItem | null | undefined): string | null;
export function verifiedJoinedParts(item: BilibiliLibraryItem | null | undefined): JoinedBilibiliPart[];
export function collapseJoinedBilibiliPartRows(
  filteredItems: readonly BilibiliLibraryItem[],
  allItems: readonly BilibiliLibraryItem[],
  expandedItemIds?: Set<string>,
  collapsedItemIds?: Set<string>,
): JoinedBilibiliDisplayItem[];
export function inspectBilibiliJoinSelection(
  items: readonly BilibiliLibraryItem[],
  itemIds: readonly string[],
): BilibiliJoinSelection;
export function buildBilibiliJoinPayload(input: {
  libraryId: string;
  rootBinding: string;
  items: readonly BilibiliLibraryItem[];
  itemIds: readonly string[];
}): BilibiliJoinPayload | null;
