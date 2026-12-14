// Registers adaptive routing's additions to the Logs page: the Adaptive Routing card at the top of
// a request's Routing tab, an Adaptive Routing filter group over the `ogr_alb_*` metadata, and that
// prefix as reserved so the Metadata grid leaves the keys to the card. The card renders only for
// logs that carry the fields.
import i18n from "i18next";
import { registerLogRoutingPanel, registerMetadataFilterGroup, registerReservedMetadataPrefix } from "@/lib/registries/logs";
import { AdaptiveRoutingLogCard } from "@/components/adaptive-routing/logRoutingCard";
import { ALB_PREFIX } from "@/components/adaptive-routing/utils";

const PROVIDER_DECISIONS = [
	"selected",
	"recheck",
	"pinned",
	"pinned_rerouted",
	"pinned_kept_failed",
	"pinned_no_alternative",
	"pinned_recheck",
	"session_affinity",
	"no_candidates",
	"disabled",
];
const KEY_DECISIONS = ["weighted", "probe", "recheck", "failover", "rule_pinned", "caller_pinned", "static", "single"];

const tr = (key: string, fallback: string) => i18n.t(key, { ns: "config", defaultValue: fallback }) as string;

registerLogRoutingPanel(AdaptiveRoutingLogCard);
registerReservedMetadataPrefix(ALB_PREFIX);
// Labels are read through getters so they follow the language the console is in when drawn.
registerMetadataFilterGroup({
	get title() {
		return tr("adaptiveRouting.log.title", "Adaptive Routing");
	},
	fields: [
		{
			key: `${ALB_PREFIX}decision`,
			get label() {
				return tr("adaptiveRouting.log.decision", "Decision");
			},
			get options() {
				return PROVIDER_DECISIONS.map((d) => ({ value: d, label: tr(`adaptiveRouting.decisions.${d}`, d) }));
			},
		},
		{
			key: `${ALB_PREFIX}key_decision`,
			get label() {
				return tr("adaptiveRouting.log.key", "Key");
			},
			get options() {
				return KEY_DECISIONS.map((d) => ({ value: d, label: tr(`adaptiveRouting.keyDecisions.${d}`, d) }));
			},
		},
	],
});

export {};
