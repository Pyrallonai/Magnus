//! Kernel-constructed single-use dispatch binding for reserved staged sends
//! (Revision 2 §1.3, §2.0). Never deserialized from routes, tools, or connectors.

/// Single-use dispatch authority binding a staged reservation and exact
/// outbound account slot / connection generation into `Kernel::execute_with_binding`.
#[derive(Clone, Debug)]
pub(crate) struct DispatchBinding {
    pub(crate) staged_id: String,
    pub(crate) reservation_id: String,
    pub(crate) operation_id: String,
    pub(crate) generation: u64,
    pub(crate) account_slot: Option<String>,
    pub(crate) connection_generation: Option<u64>,
}

impl DispatchBinding {
    pub(crate) fn new(staged_id: String, reservation_id: String, operation_id: String, generation: u64) -> Self {
        Self { staged_id, reservation_id, operation_id, generation, account_slot: None, connection_generation: None }
    }

    pub(crate) fn with_account(mut self, slot: String, connection_generation: Option<u64>) -> Self {
        self.account_slot = Some(slot);
        self.connection_generation = connection_generation;
        self
    }
}

/// Whether a tool action transmits data beyond its own private boundary for
/// Rule-of-Two / envelope enforcement.
///
/// Built-in `"local"` calls are already gated by `local::may_send` (so only
/// `local_exec` with `network: true` and `local_type` reach this check), and
/// `"payments"` actions (`purchase_request`, `purchase_fill`) contact external
/// payment/merchant endpoints.
pub(crate) fn action_transmits(f: &super::Facts, own_account_read: bool) -> bool {
    match f.connector.as_ref() {
        Some(_) => {
            f.risk == crate::tools::Risk::Irreversible
                || (f.risk.changes_state() && f.audience > crate::tools::Audience::Private)
                || (f.audience > crate::tools::Audience::Private && !own_account_read)
        }
        None => match f.app.as_str() {
            "web" => false,
            "browser" => f.risk.changes_state() && f.audience == crate::tools::Audience::Private,
            "local" | "payments" => f.risk.changes_state(),
            _ => f.risk.changes_state() && f.audience > crate::tools::Audience::Private,
        },
    }
}

impl crate::kernel::Kernel {
    /// Resolve the account for an action in `Kernel::execute_with_binding`.
    /// When `binding` is `Some`, fails closed unless an explicit canonical slot
    /// is bound and active — NEVER falls back to `resolve_account` (Revision 2 §2.0).
    pub(crate) fn resolve_action_account(
        &self,
        run: &crate::state::Run,
        c: &crate::config::Connector,
        input: &serde_json::Value,
        binding: Option<&DispatchBinding>,
    ) -> std::result::Result<crate::connectors::AccountRef, (&'static str, String)> {
        if let Some(b) = binding {
            let Some(slot) = b.account_slot.as_deref() else {
                return Err(("reservation", format!("bound dispatch for {} is missing an explicit account slot", c.name)));
            };
            return self.resolve_bound_dispatch_account(&run.person, &c.name, slot, b.connection_generation).map_err(|why| ("reservation", why));
        }
        self.resolve_account(run, c, Some(input)).map_err(|why| ("policy", why))
    }

    /// Attach a canonical bound account slot and connection generation to a
    /// `DispatchBinding` for `item` without ever using human-readable labels.
    pub(crate) fn bind_staged_dispatch_account(&self, item: &crate::staging::StagedItem, binding: DispatchBinding) -> DispatchBinding {
        if let Some(src) = item.condition.as_ref().and_then(|c| c.bound_sources.iter().find(|s| crate::open_work::same_app(Some(&s.connector), &item.app))) {
            return binding.with_account(src.slot.clone(), Some(src.connection_generation));
        }
        let explicit = item.input.get("account_slot").and_then(serde_json::Value::as_str).map(|raw| match crate::connectors::AccountSlot::parse_opt(Some(raw)) {
            Ok(Some(sl)) => sl.as_str().to_string(),
            Ok(None) => crate::state::connections::PRIMARY_SLOT.to_string(),
            // Preserve invalid slot string so `resolve_bound_dispatch_account` fails closed.
            Err(_) => raw.to_string(),
        });
        let (slot, conn_gen) = self.read(|s| {
            let slot =
                explicit.or_else(|| s.connections.default_slot(&item.person, &item.app).map(str::to_string)).unwrap_or_else(|| crate::state::connections::PRIMARY_SLOT.to_string());
            let gen = s.connections.get(&item.person, &item.app, &slot).filter(|r| r.lifecycle == crate::events::ConnectionLifecycle::Active).map(|r| r.generation);
            (slot, gen)
        });
        binding.with_account(slot, conn_gen)
    }
}
