use wasmtime::{Error, ResourceLimiter, Result, bail};

/// Limits the memory of one instance, all its memories and tables together.
pub(super) struct Limiter {
    left: usize,
    /// The strategy asked for more than it may have.
    pub(super) exceeded: bool,
    /// The machine had no memory to give, which is not the strategy's fault.
    pub(super) machine_failed: Option<Error>,
    granted: bool,
}

impl Limiter {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            left: limit,
            exceeded: false,
            machine_failed: None,
            granted: false,
        }
    }

    fn grow(&mut self, by: Option<usize>) -> Result<bool> {
        let left = by.and_then(|by| self.left.checked_sub(by));
        let Some(left) = left else {
            self.exceeded = true;
            // An error rather than `false`, so that the evaluation ends here
            // and the strategy cannot act on how much memory there is.
            bail!("out of memory");
        };
        self.left = left;
        self.granted = true;
        Ok(true)
    }

    fn failed(&mut self, error: Error) -> Result<()> {
        if self.granted {
            self.machine_failed = Some(error);
        } else {
            // A size that cannot exist was never put to `grow`.
            self.exceeded = true;
        }
        bail!("out of memory");
    }
}

impl ResourceLimiter for Limiter {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> Result<bool> {
        self.granted = false;
        // The limit the component set itself. Growing past it fails as usual.
        if maximum.is_some_and(|maximum| desired > maximum) {
            return Ok(false);
        }
        self.grow(desired.checked_sub(current))
    }

    fn memory_grow_failed(&mut self, error: Error) -> Result<()> {
        self.failed(error)
    }

    fn table_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> Result<bool> {
        self.granted = false;
        if maximum.is_some_and(|maximum| desired > maximum) {
            return Ok(false);
        }
        let elements = desired.checked_sub(current);
        self.grow(elements.and_then(|elements| elements.checked_mul(size_of::<usize>())))
    }

    fn table_grow_failed(&mut self, error: Error) -> Result<()> {
        self.failed(error)
    }
}
