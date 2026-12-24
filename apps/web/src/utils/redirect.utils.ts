import { bangManager } from "@/state/bang-manager";
import { resolveBangUrl } from "./bang.utils";

async function getBangRedirectUrl(searchInput?: string): Promise<string | null> {
  const query = (searchInput || new URL(window.location.href).searchParams.get("q") || "").trim();
  if (!query) {
    return null;
  }

  const trigger = query.match(/!(\S+)/)?.[1]?.toLowerCase();
  const bang = trigger && (await bangManager.findBang(trigger));
  if (!bang) {
    return resolveBangUrl(bangManager.getDefaultBangOrStore(), query);
  }

  return resolveBangUrl(bang, query.replace(/!\S+\s*/, "").trim());
}

export async function doRedirect(searchInput?: string): Promise<boolean> {
  const searchUrl = await getBangRedirectUrl(searchInput);

  if (!searchUrl) {
    return false;
  }

  if (searchInput) {
    window.location.href = searchUrl;
  } else {
    window.location.replace(searchUrl);
  }

  return true;
}
