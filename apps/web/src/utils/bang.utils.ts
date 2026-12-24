import type { Bang } from "gulgle-shared";

export function removeLeadingBangs(input: string) {
  return input.replace(/^!+/, "");
}

function encodeArgument(value: string) {
  // Keep repository paths such as owner/repo intact.
  return encodeURIComponent(value).replace(/%2F/g, "/");
}

export function resolveBangUrl(bang: Bang, query: string): string {
  if (!("c" in bang && bang.c)) {
    const placeholder = bang.u.includes("%s") ? "%s" : "{{{s}}}";
    if (!bang.u.includes(placeholder)) {
      return bang.u;
    }
    return query ? bang.u.replace(placeholder, encodeArgument(query)) : `https://${bang.d}`;
  }

  const placeholders = /%s|\{\{\{s\}\}\}|\{query\}|\{\*\}|\{([1-9]\d*)\}/g;
  if (!query) {
    return placeholders.test(bang.u) ? `https://${bang.d}` : bang.u;
  }

  const args = query.split(/\s+/);
  let highestPosition = 0;
  for (const match of bang.u.matchAll(placeholders)) {
    if (match[1]) {
      highestPosition = Math.max(highestPosition, Number(match[1]));
    }
  }
  if (highestPosition > args.length) {
    return `https://${bang.d}`;
  }

  return bang.u.replace(placeholders, (token, position) => {
    if (position) {
      return encodeArgument(args[Number(position) - 1]);
    }
    return encodeArgument(token === "{*}" ? args.slice(highestPosition).join(" ") : query);
  });
}
