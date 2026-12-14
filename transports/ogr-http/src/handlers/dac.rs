//! Data access control (Bifrost Enterprise `data-access-control`). Expands a
//! role's scope (own, team, business unit, customer) into the records a user
//! may see.

use std::collections::HashSet;

use ogr_framework::configstore::GovernanceData;
use ogr_framework::configstore::org::{OrgData, User, user_customers};

use crate::handlers::identity::Visibility;

/// The records `me` may see under `scope`.
pub fn compute(gov: &GovernanceData, org: &OrgData, me: &User, scope: &str) -> Visibility {
    if scope == "all-data" {
        return Visibility::all();
    }
    let mut v = Visibility::default();
    v.users.insert(me.id.clone());
    v.creators.insert(me.id.clone());
    let my_teams: HashSet<String> = me.team_ids().map(String::from).collect();
    let my_bus: HashSet<String> = me.business_unit_ids().map(String::from).collect();
    v.teams.extend(my_teams.iter().cloned());
    v.teams.extend(
        gov.teams
            .iter()
            .filter(|t| t.created_by.as_deref() == Some(&me.id))
            .map(|t| t.id.clone()),
    );
    v.business_units.extend(my_bus.iter().cloned());
    v.business_units.extend(
        org.business_units
            .iter()
            .filter(|b| b.created_by.as_deref() == Some(&me.id))
            .map(|b| b.id.clone()),
    );
    // Customers of their teams and keys, and ones they created.
    for t in gov.teams.iter().filter(|t| my_teams.contains(&t.id)) {
        v.customers.extend(t.customer_ids());
    }
    v.customers.extend(
        gov.customers
            .iter()
            .filter(|c| c.created_by.as_deref() == Some(&me.id))
            .map(|c| c.id.clone()),
    );
    let mut member_ids: HashSet<String> = HashSet::new();
    let mut key_teams: HashSet<String> = HashSet::new();
    let mut key_bus: HashSet<String> = HashSet::new();
    let mut key_customers: HashSet<String> = HashSet::new();
    match scope {
        "team-data" => {
            for u in &org.users {
                if u.team_ids().any(|t| my_teams.contains(t)) {
                    member_ids.insert(u.id.clone());
                }
            }
            key_teams.extend(my_teams.iter().cloned());
        }
        "business-unit-data" => {
            for u in &org.users {
                if u.business_unit_ids().any(|b| my_bus.contains(b)) {
                    member_ids.insert(u.id.clone());
                }
            }
            for b in org.business_units.iter().filter(|b| my_bus.contains(&b.id)) {
                v.customers.extend(b.customer_ids.iter().cloned());
            }
            key_bus.extend(my_bus.iter().cloned());
        }
        "customer-data" => {
            let customers: HashSet<String> = user_customers(gov, org, me).into_iter().collect();
            v.customers.extend(customers.iter().cloned());
            for t in &gov.teams {
                if t.customer_ids().iter().any(|c| customers.contains(c)) {
                    v.teams.insert(t.id.clone());
                    key_teams.insert(t.id.clone());
                }
            }
            for b in &org.business_units {
                if b.customer_ids.iter().any(|c| customers.contains(c)) {
                    v.business_units.insert(b.id.clone());
                    key_bus.insert(b.id.clone());
                }
            }
            for u in &org.users {
                if u.team_ids().any(|t| key_teams.contains(t))
                    || u.business_unit_ids().any(|b| key_bus.contains(b))
                {
                    member_ids.insert(u.id.clone());
                }
            }
            key_customers = customers;
        }
        _ => {}
    }
    v.users.extend(member_ids.iter().cloned());
    v.creators.extend(member_ids.iter().cloned());
    for k in &gov.virtual_keys {
        let mine = k.user_id.as_deref() == Some(&me.id)
            || (k.user_id.is_none() && k.created_by.as_deref() == Some(&me.id));
        let members = k.user_id.as_ref().is_some_and(|u| member_ids.contains(u));
        let group = k.team_id.as_ref().is_some_and(|t| key_teams.contains(t))
            || k.business_unit_id
                .as_ref()
                .is_some_and(|b| key_bus.contains(b))
            || k.customer_id
                .as_ref()
                .is_some_and(|c| key_customers.contains(c));
        if mine || members || group {
            v.virtual_keys.insert(k.id.clone());
        }
    }
    // Own-data: customers of their keys.
    for k in gov
        .virtual_keys
        .iter()
        .filter(|k| v.virtual_keys.contains(&k.id))
    {
        v.customers.extend(k.customer_id.iter().cloned());
        if let Some(t) = gov.team(k.team_id.as_deref()) {
            v.customers.extend(t.customer_ids());
        }
    }
    v
}
