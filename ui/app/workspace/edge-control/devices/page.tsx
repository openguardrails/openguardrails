import DevicesView from "@enterprise/components/edge-control/devicesView";

export default function EdgeDevicesPage() {
	return (
		<div
			className="no-padding-parent no-border-parent bg-background h-[calc(var(--app-content-viewport)_-_var(--app-bottom-padding))] w-full"
			data-testid="edge-devices-page"
		>
			<DevicesView />
		</div>
	);
}
