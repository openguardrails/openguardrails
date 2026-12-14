import InventoryView from "@enterprise/components/edge-control/inventoryView";

export default function EdgeInventoryPage() {
	return (
		<div
			className="no-padding-parent mx-auto flex h-[calc(var(--app-content-viewport)_-_var(--app-bottom-padding))] w-full flex-col p-4"
			data-testid="edge-inventory-page"
		>
			<InventoryView />
		</div>
	);
}
