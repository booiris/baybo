//! Bind the session and Worker readers to the same owner's intake.

use std::sync::Arc;

use baybo_super_agent::intake::Intake;
use baybo_super_agent::{GrantDenial, GrantError, SuperAgentError};

use crate::actor::super_agent_session::{SuperAgentSessionInput, SuperAgentSessionInputReader};
use crate::runtime::worker::{Material, MaterialReader};

/// Resolve the exact committed acceptance independently of Worker permissions.
pub fn accepted_input_reader(intake: Intake) -> SuperAgentSessionInputReader {
    Arc::new(move |reference, receipt| {
        let intake = intake.clone();
        Box::pin(async move {
            let input = intake.read_accepted_input(reference, &receipt).await?;
            Ok(SuperAgentSessionInput {
                receipt,
                text: input.text,
            })
        })
    })
}

/// Bind the Worker to the same owner and policy used for intake.
pub fn owner_material_reader(intake: Intake) -> MaterialReader {
    Arc::new(move |work, material| {
        let intake = intake.clone();
        Box::pin(async move {
            let result = match material {
                Material::Input(id) => intake.read_input(work, id).await,
                Material::Verification(proof) => intake.read_verification(work, &proof).await,
                Material::ProjectSummary(_) => return Ok(None),
            };
            match result {
                Ok(text) => Ok(text),
                Err(SuperAgentError::Grant(error)) => Err(error),
                Err(SuperAgentError::Denied) => Err(GrantError::Denied(GrantDenial::Revoked)),
                Err(_) => Ok(None),
            }
        })
    })
}
