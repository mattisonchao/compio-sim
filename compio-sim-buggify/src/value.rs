//! [`value`], the values a test forces for a named failpoint.

/// The value a test forced for the failpoint `name`, if any.
///
/// A test sets it with compio-sim's `buggify::force_value`, in any
/// `'static` type; the site gets a clone. It is `None` when nothing was
/// forced, outside a simulation and without `--cfg compio_sim`.
///
/// ```
/// use std::time::Duration;
///
/// fn advertise_delay() -> Duration {
///     compio_sim_buggify::value::<Duration>("commit-advertise-delay").unwrap_or(Duration::ZERO)
/// }
/// # assert_eq!(advertise_delay(), Duration::ZERO);
/// ```
///
/// # Panics
///
/// Panics if the value forced for `name` is not a `T`.
#[must_use]
pub fn value<T: Clone + 'static>(name: &str) -> Option<T> {
    #[cfg(compio_sim)]
    {
        let value = crate::hook::value(name)?;
        match value.downcast_ref::<T>() {
            Some(value) => Some(value.clone()),
            None => panic!(
                "compio-sim-buggify: the value forced for {name:?} is not a {}",
                std::any::type_name::<T>()
            ),
        }
    }
    #[cfg(not(compio_sim))]
    {
        let _ = name;
        None
    }
}
