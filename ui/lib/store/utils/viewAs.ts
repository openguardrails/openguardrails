// View-as: an admin reads the dashboard as another user. The choice lives in
// this tab's sessionStorage, so the admin's own tab is untouched; every API call
// from the tab carries X-OGR-View-As (see baseApi), and the server allows only
// reads while it is set.

const KEY = "ogr.viewAs";
const PARAM = "view_as";

function adoptFromUrl() {
	if (typeof window === "undefined") return;
	try {
		const url = new URL(window.location.href);
		const id = url.searchParams.get(PARAM);
		if (id) {
			sessionStorage.setItem(KEY, id);
			url.searchParams.delete(PARAM);
			window.history.replaceState(window.history.state, "", url.toString());
		}
	} catch {
		// Storage unavailable: no view-as.
	}
}

adoptFromUrl();

export const getViewAsUserId = (): string | null => {
	if (typeof window === "undefined") return null;
	try {
		return sessionStorage.getItem(KEY);
	} catch {
		return null;
	}
};

/** Opens the dashboard in a new tab, viewing as `userId`. */
export const openViewAsTab = (userId: string) => {
	if (typeof window === "undefined") return;
	const url = new URL(window.location.origin + window.location.pathname);
	url.searchParams.set(PARAM, userId);
	window.open(url.toString(), "_blank", "noopener");
};

/** Leaves view-as: closes the tab when it was opened for it, else reloads as yourself. */
export const stopViewAs = () => {
	if (typeof window === "undefined") return;
	try {
		sessionStorage.removeItem(KEY);
	} catch {
		// ignore
	}
	window.close();
	// window.close is refused for tabs the script did not open; fall back to a reload.
	window.location.reload();
};
