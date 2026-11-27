// Shared by Chrome/Edge/Brave and Firefox.
// No token is embedded in the extension: the token is requested from Droven via /pair
// (only answered for requests coming from a browser extension) and then saved in storage.
const api = typeof browser !== "undefined" ? browser : chrome;
const BASE = "http://127.0.0.1:38621";

async function getToken(force = false) {
  if (!force) {
    const saved = await api.storage.local.get("token");
    if (saved.token) return saved.token;
  }
  const r = await fetch(`${BASE}/pair`, { method: "POST" });
  if (!r.ok) throw new Error("pairing failed");
  const { token } = await r.json();
  await api.storage.local.set({ token });
  return token;
}

// true = Droven accepted this download.
async function sendToDroven(payload) {
  for (let attempt = 0; attempt < 2; attempt++) {
    const token = await getToken(attempt > 0); // second attempt: request a fresh token
    const res = await fetch(`${BASE}/add`, {
      method: "POST",
      headers: { "Content-Type": "application/json", "X-RustDM-Token": token },
      body: JSON.stringify(payload),
    });
    if (res.status !== 401) return res.ok;
  }
  return false;
}

api.downloads.onCreated.addListener(async (item) => {
  try {
    const url = item.finalUrl || item.url;
    if (!/^https?:/i.test(url)) return; // ignore blob:, data:, etc.

    const cookies = await api.cookies.getAll({ url });
    const cookie = cookies.map((k) => `${k.name}=${k.value}`).join("; ");

    const ok = await sendToDroven({
      url,
      referer: item.referrer || null,
      cookies: cookie || null,
      user_agent: navigator.userAgent,
    });

    if (ok) {
      // Accepted by Droven: cancel the browser's own download.
      await api.downloads.cancel(item.id);
      try { await api.downloads.removeFile(item.id); } catch (e) {}
      await api.downloads.erase({ id: item.id });
    }
  } catch (e) {
    // Droven is not running -> let the browser download normally.
  }
});
