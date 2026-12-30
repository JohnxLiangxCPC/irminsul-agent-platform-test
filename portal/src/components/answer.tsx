// No HTML parser. Only a small set of inline spans and HTTPS links are
// recognized. Everything else, including malformed links, remains text.
function inline(text: string) {
  const parts = text.split(/(\*\*[^*\n]{1,500}\*\*|\x60[^\x60\n]{1,500}\x60|\[[^\]\n]{1,160}\]\([^\s()]{1,1024}\))/g);
  return parts.map((part, i) => {
    if (!(i % 2)) return part;
    if (part.startsWith("**")) return <strong key={i}>{part.slice(2, -2)}</strong>;
    if (part.startsWith("\u0060")) return <code key={i}>{part.slice(1, -1)}</code>;
    const split = part.indexOf("](");
    const target = part.slice(split + 2, -1);
    if (/^https:\/\//i.test(target) && !/[\\\x00-\x1F]/.test(target)) {
      try {
        const url = new URL(target);
        if (!url.username && !url.password && url.protocol === "https:") {
          return <a key={i} href={url.href} target="_blank" rel="noopener noreferrer nofollow">{part.slice(1, split)}</a>;
        }
      } catch { /* Keep invalid URLs in the plain-text fallback. */ }
    }
    return part;
  });
}

export function Answer({ text }: { text: string }) {
  return <div class="answer">{inline(text)}</div>;
}
