//! A shared handle whose `Send`/`Sync` are free for rustc to prove.
//!
//! `matrix_sdk::Client` is made of so many types that proving it `Send + Sync`
//! takes rustc seconds, and each `#[async_trait]` method that holds one (even
//! as `&Bot` or `&Ctx`) proves it again. `Erased<T>` proves it once, in
//! [`Erased::new`], and only shows `dyn Get<T> + Send + Sync` after that.

use std::{ops::Deref, sync::Arc};

trait Get<T> {
    fn get(&self) -> &T;
}

impl<T> Get<T> for T {
    fn get(&self) -> &T {
        self
    }
}

pub struct Erased<T: 'static>(Arc<dyn Get<T> + Send + Sync>);

impl<T: Send + Sync + 'static> Erased<T> {
    pub fn new(value: T) -> Self {
        Self(Arc::new(value))
    }
}

impl<T> Clone for Erased<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> Deref for Erased<T> {
    type Target = T;

    fn deref(&self) -> &T {
        (*self.0).get()
    }
}
