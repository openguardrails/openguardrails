// Registers the business unit picker so the virtual key sheet offers business unit owners.
import { registerBusinessUnitPicker } from "@/lib/registries/businessUnitPicker";
import { BusinessUnitPicker } from "@/components/business-units/businessUnitPicker";

registerBusinessUnitPicker(BusinessUnitPicker);

export {};
