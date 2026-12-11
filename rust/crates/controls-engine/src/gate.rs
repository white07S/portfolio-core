/// What must hold before the startup hold may be released.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupPrerequisite {
    Reconciliation,
    /// Execution's own order report of every account ended complete and agreeing.
    OrderReport,
    DataUsable,
    SessionUsable,
    ActivationApproved,
}

/// What must hold before the fault hold may be released.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultPrerequisite {
    Reconciliation,
    /// Execution's own order report of every account ended complete and agreeing.
    OrderReport,
    /// The inputs that failed have been resolved.
    InputsResolved,
    /// The timers the fault suspended run again.
    TimersResumed,
}

/// The latest known state of each startup prerequisite.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StartupGate {
    pub reconciled: bool,
    pub order_report: bool,
    pub data_usable: bool,
    pub session_usable: bool,
    pub activation_approved: bool,
}

impl StartupGate {
    pub(crate) fn set(&mut self, prerequisite: StartupPrerequisite, met: bool) {
        match prerequisite {
            StartupPrerequisite::Reconciliation => self.reconciled = met,
            StartupPrerequisite::OrderReport => self.order_report = met,
            StartupPrerequisite::DataUsable => self.data_usable = met,
            StartupPrerequisite::SessionUsable => self.session_usable = met,
            StartupPrerequisite::ActivationApproved => self.activation_approved = met,
        }
    }

    pub(crate) fn first_missing(self) -> Option<StartupPrerequisite> {
        if !self.reconciled {
            Some(StartupPrerequisite::Reconciliation)
        } else if !self.order_report {
            Some(StartupPrerequisite::OrderReport)
        } else if !self.data_usable {
            Some(StartupPrerequisite::DataUsable)
        } else if !self.session_usable {
            Some(StartupPrerequisite::SessionUsable)
        } else if !self.activation_approved {
            Some(StartupPrerequisite::ActivationApproved)
        } else {
            None
        }
    }
}

/// The latest known state of each fault prerequisite. A new fault clears all of them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FaultGate {
    pub reconciled: bool,
    pub order_report: bool,
    pub inputs_resolved: bool,
    pub timers_resumed: bool,
}

impl FaultGate {
    pub(crate) fn set(&mut self, prerequisite: FaultPrerequisite, met: bool) {
        match prerequisite {
            FaultPrerequisite::Reconciliation => self.reconciled = met,
            FaultPrerequisite::OrderReport => self.order_report = met,
            FaultPrerequisite::InputsResolved => self.inputs_resolved = met,
            FaultPrerequisite::TimersResumed => self.timers_resumed = met,
        }
    }

    pub(crate) fn first_missing(self) -> Option<FaultPrerequisite> {
        if !self.reconciled {
            Some(FaultPrerequisite::Reconciliation)
        } else if !self.order_report {
            Some(FaultPrerequisite::OrderReport)
        } else if !self.inputs_resolved {
            Some(FaultPrerequisite::InputsResolved)
        } else if !self.timers_resumed {
            Some(FaultPrerequisite::TimersResumed)
        } else {
            None
        }
    }
}
