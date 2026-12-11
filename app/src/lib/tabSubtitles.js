// Pure helpers that decide the disambiguating subtitle of tabs sharing a title.

export function effectiveAncestors(title, ancestors) {
  const t = (title || "").trim();
  const out = [...(ancestors || [])];
  // Drop trailing ancestor segments identical to the tab's own title
  // (e.g. a single-volume folder "佛说兜沙经" containing doc "佛说兜沙经").
  while (out.length > 0 && (out[out.length - 1] || "").trim() === t) {
    out.pop();
  }
  return out;
}

export function computeDisambiguators(items) {
  const result = new Map();
  const byTitle = new Map();
  for (const item of items) {
    result.set(item.id, "");
    const title = (item.title || "").trim();
    if (!title) continue;
    const key = `${item.kind || "doc"}:${title}`;
    let list = byTitle.get(key);
    if (!list) {
      list = [];
      byTitle.set(key, list);
    }
    list.push(item);
  }
  const solve = (group, getAncestors, initDepth) => {
    const depth = new Map(group.map((it) => [it.id, initDepth(it, getAncestors(it))]));
    const labelOf = (it) => {
      const anc = getAncestors(it);
      const d = depth.get(it.id) || 0;
      return d > 0 ? anc.slice(-d).join("/") : "";
    };
    let progress = true;
    while (progress) {
      progress = false;
      const counts = new Map();
      for (const it of group) {
        const lbl = labelOf(it);
        counts.set(lbl, (counts.get(lbl) || 0) + 1);
      }
      for (const it of group) {
        const lbl = labelOf(it);
        const d = depth.get(it.id) || 0;
        const anc = getAncestors(it);
        if ((counts.get(lbl) || 0) > 1 && d < anc.length) {
          depth.set(it.id, d + 1);
          progress = true;
        }
      }
    }
    return new Map(group.map((it) => [it.id, labelOf(it)]));
  };
  for (const group of byTitle.values()) {
    if (group.length < 2) continue;
    const labels = solve(
      group,
      (it) => it.ancestors,
      (_it, anc) => Math.min(1, anc.length),
    );
    // If stripping same-name trailing ancestors caused two tabs to collide
    // (e.g. "我的知识库 › 笔记 1" vs "我的知识库 › 笔记 1 › 笔记 1"),
    // fall back to full `rawAncestors` for the colliding items.
    const byLabel = new Map();
    for (const it of group) {
      const lbl = labels.get(it.id) || "";
      let list = byLabel.get(lbl);
      if (!list) {
        list = [];
        byLabel.set(lbl, list);
      }
      list.push(it);
    }
    for (const colliding of byLabel.values()) {
      if (colliding.length < 2) continue;
      const rawLabels = solve(
        colliding,
        (it) => it.rawAncestors || it.ancestors,
        (it, anc) => {
          if (!anc.length) return 0;
          const lastSame = (anc[anc.length - 1] || "").trim() === (it.title || "").trim();
          return Math.min(lastSame ? 2 : 1, anc.length);
        },
      );
      for (const [id, lbl] of rawLabels) labels.set(id, lbl);
    }
    for (const it of group) {
      result.set(it.id, labels.get(it.id) || "");
    }
  }
  return result;
}
