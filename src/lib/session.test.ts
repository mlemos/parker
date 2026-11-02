import { describe, expect, it } from "vitest";
import { isFirstLaunch, statusOf } from "./session.ts";
import type { Buffer } from "./layout.ts";

describe("isFirstLaunch", () => {
  it("is true when nothing was ever saved", () => {
    expect(isFirstLaunch({ open: [], active: null, theme: null })).toBe(true);
  });
  it("is false for a session with notes open", () => {
    expect(isFirstLaunch({ open: ["a.md"], active: "a.md", theme: null })).toBe(false);
  });
  it("is false for a session whose panes are empty — the pane was emptied on purpose", () => {
    expect(
      isFirstLaunch({
        open: [],
        active: null,
        theme: null,
        layout: { id: "g", kind: "group", tabs: [], active: null, mode: "edit" },
      })
    ).toBe(false);
  });
  it("tolerates a session file from before `open` existed", () => {
    expect(isFirstLaunch({ active: null, theme: null } as never)).toBe(true);
  });
});

describe("statusOf", () => {
  it("lists the tab dot of every note that isn't saved, and never a draft", () => {
    const buffers: Buffer[] = [
      { name: "a.md", content: "", dirty: false, disk: "" },
      { name: "b.md", content: "", dirty: true, disk: "" },
      { name: "c.md", content: "", dirty: false, disk: "", changed: [2] },
      { name: "d.md", content: "", dirty: true, disk: "", conflict: { disk: "x" } },
      { name: "e.md", content: "", dirty: false, disk: "", gone: true },
      { name: "draft:1", content: "", dirty: true, disk: "", draft: { folder: "", ext: "md" } },
    ];
    expect(statusOf(buffers)).toEqual({ "b.md": "dirty", "c.md": "unseen", "d.md": "conflict", "e.md": "error" });
  });
});
