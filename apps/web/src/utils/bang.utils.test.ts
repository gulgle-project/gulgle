import { resolveBangUrl } from "./bang.utils";

const github = {
  c: true,
  d: "github.com",
  s: "Pull request",
  t: "ghpr",
  u: "https://github.com/{1}/pull/{2}",
} as const;

test("expands a repository path and pull request number", () => {
  expect(resolveBangUrl(github, "gulgle-project/gulgle 42")).toBe("https://github.com/gulgle-project/gulgle/pull/42");
});

test("uses the highest position for the remainder regardless of placeholder order", () => {
  const bang = { ...github, u: "https://example.org/?q={*}&a={2}&b={1}&again={2}" };
  expect(resolveBangUrl(bang, "one   two\tcafé & #3")).toBe(
    "https://example.org/?q=caf%C3%A9%20%26%20%233&a=two&b=one&again=two",
  );
});

test("supports full queries alongside numbered arguments without expanding user input", () => {
  const bang = { ...github, u: "https://example.org/{1}?q={query}&a=%s&b={{{s}}}" };
  expect(resolveBangUrl(bang, "a {1}")).toBe("https://example.org/a?q=a%20%7B1%7D&a=a%20%7B1%7D&b=a%20%7B1%7D");
});

test("falls back to the homepage when a required argument is missing", () => {
  expect(resolveBangUrl(github, "")).toBe("https://github.com");
  expect(resolveBangUrl(github, "owner/repo")).toBe("https://github.com");
});

test("keeps direct links and built-in bang syntax intact", () => {
  const direct = { ...github, u: "https://github.com/pulls" };
  expect(resolveBangUrl(direct, "")).toBe(direct.u);
  expect(resolveBangUrl(direct, "extra words")).toBe(direct.u);
  const builtin = { d: "example.org", s: "Example", t: "ex", u: "https://example.org/{1}?q={{{s}}}" };
  expect(resolveBangUrl(builtin, "a b")).toBe("https://example.org/{1}?q=a%20b");
});
