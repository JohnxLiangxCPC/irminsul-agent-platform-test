export function sessionConfig() {
  return {
    baseUrl: location.origin,
    mode: "same-origin",
    credentials: "same-origin",
    redirect: "error",
    cache: "no-store",
  } as const;
}

// The server resolves the provider and validates the return path again after sign-in.
export function loginPath(provider: string) {
  if (!/^[A-Za-z0-9_-]{1,64}$/.test(provider)) throw new Error("Invalid provider");
  return "/auth/login?" + new URLSearchParams({ provider, returnTo: "/" });
}
