// Chain selection for the Fluid dashboard pages. Load it before ui/filters.js (end of <body>, after the header).
//  - window.FluidChain: the selected chain ({ id, name, explorer, llama, native }), from `?chain=` (Ethereum by default)
//  - pages that exist on one chain only redirect to their counterpart (DEX v2 and Governance are Ethereum-only,
//    token-bridged.html shows FLUID on chains where it is bridged)
//  - links to those pages are rewritten or hidden, `[data-chain-name]` elements get the chain name
//  - an Ethereum | Arbitrum | Jupiter Lend | Methodology switch is added to the page header, under a link to the X profile
//  - Jupiter Lend (`?chain=solana`, the Solana port of Fluid) only has the pages listed in SOLANA_PAGES so far: the
//    others are hidden from the navigation and redirect to the first available page; fToken reads as jlToken, and
//    token-jup.html (JUP) takes the place of the FLUID pages
(function () {
  const CHAINS = {
    "1": { id: "1", name: "Ethereum", explorer: "https://etherscan.io", llama: "ethereum", native: "ETH" },
    "42161": { id: "42161", name: "Arbitrum", explorer: "https://arbiscan.io", llama: "arbitrum", native: "ETH" },
    // same /address/, /tx/ and /block/ paths as the EVM explorers
    solana: { id: "solana", name: "Solana", label: "Jupiter Lend", explorer: "https://explorer.solana.com", llama: "solana", native: "SOL" },
  };
  const SOLANA_PAGES = ["summary.html", "lending.html", "vaults.html", "dex.html", "dex-positions.html", "liquidations.html", "financials.html", "token-jup.html", "methodology.html"];
  const q = new URLSearchParams(location.search);
  const ALIAS = { ethereum: "1", eth: "1", mainnet: "1", arbitrum: "42161", arb: "42161", jupiter: "solana", sol: "solana" };
  const asked = (q.get("chain") || "").toLowerCase();
  const id = CHAINS[asked] ? asked : ALIAS[asked] || "1";
  // keep the address bar on the canonical id, so shared links and the period carry stay consistent
  if (q.has("chain") && q.get("chain") !== id) {
    if (id === "1") q.delete("chain"); else q.set("chain", id);
    const qs = q.toString();
    history.replaceState(history.state, "", location.pathname + (qs ? "?" + qs : "") + location.hash);
  }
  const chain = CHAINS[id];
  window.FluidChain = chain;
  window.FluidChains = CHAINS;

  // page → counterpart on the other kind of chain
  const ETH_ONLY = { "dex-v2.html": "dex.html", "governance.html": "token-bridged.html", "token.html": "token-bridged.html", "token-jup.html": "token-bridged.html" };
  const BRIDGED_ONLY = { "token-bridged.html": "token.html", "token-jup.html": "token.html" };
  // Jupiter Lend: the JUP page takes the place of the FLUID pages
  const SOL_SWAP = { "dex-v2.html": "dex.html", "governance.html": "token-jup.html", "token.html": "token-jup.html", "token-bridged.html": "token-jup.html" };
  const swapFor = c => c === "1" ? BRIDGED_ONLY : c === "solana" ? SOL_SWAP : ETH_ONLY;
  const page = location.pathname.split("/").pop() || "summary.html";
  const swap = swapFor(id);
  if (swap[page]) { location.replace(swap[page] + location.search + location.hash); return; }
  if (id === "solana" && !SOLANA_PAGES.includes(page)) { location.replace(SOLANA_PAGES[0] + location.search + location.hash); return; }

  function urlFor(target) {
    const p = new URLSearchParams(location.search);
    if (target === "1") p.delete("chain"); else p.set("chain", target);
    // page toggles may not exist on the other chain's page: keep only the period
    for (const k of [...p.keys()]) if (!["chain", "range", "from", "to"].includes(k)) p.delete(k);
    const map = swapFor(target);
    const qs = p.toString();
    let to = map[page] || page;
    if (target === "solana" && !SOLANA_PAGES.includes(to)) to = SOLANA_PAGES[0];
    return to + (qs ? "?" + qs : "") + location.hash;
  }

  // links: point to this chain's version of a page, hide links to pages it does not have
  const HIDE = id === "1" ? [] : ["dex-v2.html", "governance.html"];
  const solanaHidden = name => id === "solana" && !SOLANA_PAGES.includes(name);
  const REWRITE = id === "1" ? { "token-bridged.html": "token.html", "token-jup.html": "token.html" }
    : id === "solana" ? { "token.html": "token-jup.html", "token-bridged.html": "token-jup.html" }
    : { "token.html": "token-bridged.html", "token-jup.html": "token-bridged.html" };
  for (const a of document.querySelectorAll("a[href]")) {
    const raw = a.getAttribute("href");
    const m = raw.match(/^([\w-]+\.html)(.*)$/);
    if (!m) continue;
    const name = REWRITE[m[1]] || m[1];
    if (solanaHidden(name) && a.classList.contains("brand")) { a.setAttribute("href", SOLANA_PAGES[0] + m[2]); continue; }
    if (HIDE.includes(m[1]) || solanaHidden(name)) { a.hidden = true; a.setAttribute("aria-hidden", "true"); continue; }
    if (REWRITE[m[1]]) a.setAttribute("href", name + m[2]);
    if (name === "token-jup.html") a.textContent = a.textContent.replace(/FLUID/g, "JUP");
  }
  // a sub-navigation left with one entry is noise
  for (const nav of document.querySelectorAll(".subnav")) {
    if ([...nav.querySelectorAll("a")].filter(a => !a.hidden).length < 2) nav.hidden = true;
  }
  for (const e of document.querySelectorAll("[data-chain-name]")) e.textContent = chain.name;
  document.documentElement.dataset.chain = id;
  // tab title: "<page> · <chain> · Fluid" (Methodology covers every chain)
  if (page !== "methodology.html") document.title = document.title.replace(/ · Fluid$/, ` · ${chain.label || chain.name} · Fluid`);

  // header switch: the chains, then Methodology (one page for all chains)
  const onMethod = page === "methodology.html";
  const header = document.querySelector(".wrap > header");
  if (header) {
    const sw = document.createElement("nav");
    sw.className = "chain-sw";
    sw.setAttribute("aria-label", "Chain and methodology");
    // From the methodology, a chain opens that chain's Summary.
    const hrefFor = cid => onMethod ? urlFor(cid).replace(/^methodology\.html/, "summary.html").replace(/#.*$/, "") : urlFor(cid);
    for (const c of Object.values(CHAINS)) {
      const a = document.createElement("a");
      a.textContent = c.label || c.name;
      a.href = hrefFor(c.id);
      const cur = c.id === id && !onMethod;
      if (cur) a.setAttribute("aria-current", "true");
      // the period may have changed since load: rebuild the target at click time
      a.addEventListener("click", e => { if (cur) { e.preventDefault(); return; } a.href = hrefFor(c.id); });
      sw.append(a);
    }
    const m = document.createElement("a");
    m.textContent = "Methodology";
    m.className = "sw-method";
    const methodHref = () => {
      const p = new URLSearchParams(location.search);
      for (const k of [...p.keys()]) if (!["chain", "range", "from", "to"].includes(k)) p.delete(k);
      const qs = p.toString();
      return "methodology.html" + (qs ? "?" + qs : "");
    };
    m.href = methodHref();
    if (onMethod) m.setAttribute("aria-current", "page");
    m.addEventListener("click", e => { if (onMethod) { e.preventDefault(); return; } m.href = methodHref(); });
    sw.append(m);
    // X profile, top right corner of the band, above the switch
    const side = document.createElement("div");
    side.className = "head-side";
    side.innerHTML = '<a class="x-card" href="https://x.com/stengarl" target="_blank" rel="noopener" aria-label="@stengarl on X (opens in a new tab)"><svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><path d="M18.244 2.25h3.308l-7.227 8.26 8.502 11.24H16.17l-5.214-6.817L4.99 21.75H1.68l7.73-8.835L1.254 2.25H8.08l4.713 6.231zm-1.161 17.52h1.833L7.084 4.126H5.117z"/></svg><span>@stengarl</span></a>';
    side.append(sw);
    header.append(side);
  }
  // Jupiter Lend names its fTokens jlTokens: rewrite visible text, including what the page renders later
  if (id === "solana") {
    // wording that differs on Jupiter Lend
    const WORDS = [[/fToken/g, "jlToken"], [/Fluid and Merkl rewards/g, "Jupiter Lend rewards"], [/Fluid rewards/g, "Jupiter Lend rewards"],
      [/Fluid API/g, "Jupiter API"], [/\bBlock (?=\d)/g, "Slot "], [/\bblock (?=\d)/g, "slot "], [/positions at block/g, "positions at slot"], [/the FLUID token/g, "the JUP token"],
      [/Not measured yet: rerun the collector/g, "Liquidation delays are not measured on Jupiter Lend"],
      [/\bthe Reserve\b/g, "the revenue collector"], [/\bReserve\b/g, "Revenue collector"]];
    const swapStr = v => WORDS.reduce((x, [re, to]) => x.replace(re, to), v);
    const swapText = n => { const v = swapStr(n.nodeValue); if (v !== n.nodeValue) n.nodeValue = v; };
    const fixAttrs = e => {
      for (const a of ["aria-label", "title"]) {
        const v = e.getAttribute(a);
        if (v && swapStr(v) !== v) e.setAttribute(a, swapStr(v));
      }
    };
    const fix = root => {
      const w = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
      for (let n = w.nextNode(); n; n = w.nextNode()) swapText(n);
      if (root.nodeType === 1) { fixAttrs(root); root.querySelectorAll("[aria-label],[title]").forEach(fixAttrs); }
    };
    fix(document.body);
    new MutationObserver(ms => {
      for (const m of ms) {
        if (m.type === "characterData") { swapText(m.target); continue; }
        for (const n of m.addedNodes) n.nodeType === 3 ? swapText(n) : n.nodeType === 1 && fix(n);
      }
    }).observe(document.body, { childList: true, subtree: true, characterData: true });
  }
})();
