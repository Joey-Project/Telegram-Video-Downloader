import { describe, expect, it } from "vitest";
import {
  MAX_BILIBILI_JOIN_ITEMS,
  buildBilibiliJoinPayload,
  collapseJoinedBilibiliPartRows,
  inspectBilibiliJoinSelection,
  verifiedJoinedParts,
} from "../public/file/bilibili-join.js";

const ROOT_BINDING = `v1:${"a".repeat(64)}`;
const BVID = "BV1xx411c7mD";
const OTHER_BVID = "BV1ab411c7mD";

function original(id: string, cid: number, bvid = BVID, overrides: Record<string, unknown> = {}) {
  return {
    id,
    title: `Original ${id}`,
    relative_path: `Films/${id}.mkv`,
    presence: "present",
    source_ids: [bvid, `cid${cid}`],
    ...overrides,
  };
}

function joined(overrides: Record<string, unknown> = {}) {
  return {
    id: "joined-output",
    title: "Joined output",
    relative_path: "Films/Joined.mkv",
    presence: "present",
    source_ids: [BVID],
    joined_parts: [
      { cid: 101, page: 1, start_us: 0, end_us: 10_000_000 },
      { cid: 202, page: 2, start_us: 10_000_000, end_us: 25_000_000 },
    ],
    ...overrides,
  };
}

describe("Bilibili join action and joined rows", () => {
  it("builds the exact library-bound payload from opaque IDs only", () => {
    const items = [original("opaque-1", 101), original("opaque-2", 202)];
    expect(buildBilibiliJoinPayload({
      libraryId: "library-1",
      rootBinding: ROOT_BINDING,
      items,
      itemIds: ["opaque-2", "opaque-1"],
    })).toEqual({
      library_id: "library-1",
      root_binding: ROOT_BINDING,
      item_ids: ["opaque-2", "opaque-1"],
    });
    expect(JSON.stringify(buildBilibiliJoinPayload({
      libraryId: "library-1",
      rootBinding: ROOT_BINDING,
      items,
      itemIds: ["opaque-1"],
    }))).not.toContain("Films/");
  });

  it("requires one present BV, distinct selected IDs, and respects its 500 item cap", () => {
    const items = [
      original("one", 101),
      original("two", 202),
      original("other", 303, OTHER_BVID),
      original("missing", 404, BVID, { presence: "missing" }),
      joined(),
    ];
    expect(inspectBilibiliJoinSelection(items, ["one", "two"]).ok).toBe(true);
    expect(inspectBilibiliJoinSelection(items, ["one", "other"]).reason).toMatch(/one Bilibili video/u);
    expect(inspectBilibiliJoinSelection(items, ["missing"]).reason).toMatch(/no longer present/u);
    expect(inspectBilibiliJoinSelection(items, ["one", "one"]).reason).toMatch(/invalid/u);
    expect(inspectBilibiliJoinSelection(items, ["joined-output"]).reason).toMatch(/original parts/u);
    expect(MAX_BILIBILI_JOIN_ITEMS).toBe(500);
    const tooMany = Array.from({ length: MAX_BILIBILI_JOIN_ITEMS + 1 }, (_, index) => `opaque-${index}`);
    expect(inspectBilibiliJoinSelection([], tooMany).reason).toMatch(/at most 500/u);
  });

  it("shows the joined row for matching original filters and keeps originals expandable", () => {
    const output = joined();
    const partOne = original("part-one", 101);
    const partTwo = original("part-two", 202);
    const all = [output, partOne, partTwo];

    const filteredByOriginal = collapseJoinedBilibiliPartRows([partOne], all);
    expect(filteredByOriginal).toHaveLength(1);
    expect(filteredByOriginal[0]).toMatchObject({
      id: "joined-output",
      joined_expanded: true,
      joined_original_count: 2,
      joined_match_count: 1,
    });
    expect(filteredByOriginal[0]?.joined_originals?.map((item) => item.id)).toEqual(["part-one", "part-two"]);

    const allRows = collapseJoinedBilibiliPartRows(all, all);
    expect(allRows.map((item) => item.id)).toEqual(["joined-output"]);
    expect(allRows[0]).toMatchObject({ joined_expanded: false, joined_original_count: 2 });

    const reShown = collapseJoinedBilibiliPartRows(all, all, new Set(["joined-output"]));
    expect(reShown[0]?.joined_originals).toHaveLength(2);
  });

  it("keeps originals visible when a CID mapping is ambiguous or a part is unavailable", () => {
    const output = joined();
    const partOne = original("part-one", 101);
    const partTwo = original("part-two", 202);
    const duplicate = original("part-one-copy", 101);
    expect(collapseJoinedBilibiliPartRows([output, partOne, partTwo, duplicate], [output, partOne, partTwo, duplicate])
      .map((item) => item.id)).toEqual(["joined-output", "part-one", "part-two", "part-one-copy"]);

    const missing = { ...partTwo, presence: "missing" };
    expect(collapseJoinedBilibiliPartRows([output, partOne, missing], [output, partOne, missing])
      .map((item) => item.id)).toEqual(["joined-output", "part-one", "part-two"]);

    const competingOutput = joined({ id: "competing-output" });
    expect(collapseJoinedBilibiliPartRows([output, competingOutput, partOne, partTwo], [output, competingOutput, partOne, partTwo])
      .map((item) => item.id)).toEqual(["joined-output", "competing-output", "part-one", "part-two"]);
  });

  it("accepts only bounded, typed, ordered half-open part ranges", () => {
    expect(verifiedJoinedParts(joined())).toEqual(joined().joined_parts);
    const rounded = joined({ joined_parts: [
      { cid: 101, page: 1, start_us: 21_000, end_us: 10_021_000 },
      { cid: 202, page: 2, start_us: 10_020_000, end_us: 25_021_000 },
    ] });
    expect(verifiedJoinedParts(rounded)).toEqual(rounded.joined_parts);
    expect(verifiedJoinedParts(joined({ joined_parts: [
      { cid: 101, page: 1, start_us: 0, end_us: 10_000_000 },
      { cid: 202, page: 2, start_us: 9_000_000, end_us: 25_000_000 },
    ] }))).toEqual([]);
    expect(verifiedJoinedParts(joined({ joined_parts: [
      { cid: 101, page: 1, start_us: 0, end_us: 10_000_000, path: "private.mkv" },
      { cid: 202, page: 2, start_us: 10_000_000, end_us: 25_000_000 },
    ] }))).toEqual([]);
  });
});
