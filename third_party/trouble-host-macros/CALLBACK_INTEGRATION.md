# Integrating Callback Service Macro

This document shows how to integrate the callback-based service macro into the existing `trouble-host-macros` crate.

## Add to lib.rs

```rust
// In host-macros/src/lib.rs

mod callback_service;
use callback_service::{CallbackServiceBuilder, ServiceArgs};

/// Callback-based GATT Service macro
///
/// This macro allows defining GATT services using methods as characteristic handlers,
/// providing full control over read/write logic.
///
/// # Example
///
/// ```rust,no_run
/// use trouble_host::prelude::*;
///
/// #[gatt_service(uuid = service::BATTERY)]
/// struct BatteryService {
///     battery_level: u8,
/// }
///
/// impl BatteryService {
///     #[characteristic(uuid = characteristic::BATTERY_LEVEL, read, notify)]
///     async fn level(&self, req: GattRequest) -> Result<(), AttErrorCode> {
///         match req {
///             GattRequest::Read { offset, output } => {
///                 if offset > 0 { return Ok(()); }
///                 output[0] = self.battery_level;
///                 Ok(())
///             }
///             _ => Err(AttErrorCode::WRITE_NOT_PERMITTED)
///         }
///     }
/// }
/// ```
#[proc_macro_attribute]
pub fn gatt_service(args: TokenStream, input: TokenStream) -> TokenStream {
    // Parse service arguments (UUID)
    let service_args = parse_macro_input!(args as ServiceArgs);

    // We expect this to be called on a struct
    let service_struct = parse_macro_input!(input as ItemStruct);

    // Store the struct for later (we'll need it when we see the impl block)
    // This is a limitation: we need both the struct AND impl block
    // One solution: require both in the same invocation
    // Another: use a different approach where we only annotate the impl block

    // For now, just return the struct and require a separate #[gatt_service_impl] on the impl block
    TokenStream::from(quote! {
        #[derive(GattServiceStruct)]
        #service_struct
    })
}

/// Alternative approach: Single macro on impl block that generates everything
#[proc_macro_attribute]
pub fn gatt_service_impl(args: TokenStream, input: TokenStream) -> TokenStream {
    let service_args = parse_macro_input!(args as ServiceArgs);
    let impl_block = parse_macro_input!(input as ItemImpl);

    // Extract the struct name from the impl block
    let struct_name = match &*impl_block.self_ty {
        syn::Type::Path(type_path) => {
            type_path.path.segments.last().unwrap().ident.clone()
        }
        _ => {
            return TokenStream::from(
                Error::new_spanned(&impl_block.self_ty, "Expected a struct name")
                    .to_compile_error()
            );
        }
    };

    // We need the struct definition too, but we don't have it here
    // This is a limitation of proc macros - they can't see other items

    // Best approach: Have the macro work on just the impl block and assume the struct exists
    // Or: Use a helper attribute to mark the struct and link them

    // ... implement
}
```

## Better Approach: Two-Phase Macro

Since proc macros can't easily access both the struct and impl block, here's a better design:

### Phase 1: Mark the struct

```rust
#[gatt_service_struct(uuid = service::BATTERY)]
struct BatteryService {
    battery_level: u8,
}
```

This macro just stores metadata and passes through the struct.

### Phase 2: Process the impl block

```rust
#[gatt_service_impl]
impl BatteryService {
    #[characteristic(...)]
    async fn level(&self, req: GattRequest) -> Result<(), AttErrorCode> {
        // ...
    }
}
```

This macro:
1. Looks up the service UUID from the type system (or requires it again)
2. Generates all the attribute table code
3. Preserves the original impl block

## Simplest Approach: Combined Syntax

Actually, the **simplest and best approach** is to put everything in the impl block:

```rust
struct BatteryService {
    battery_level: u8,
}

#[gatt_service(uuid = service::BATTERY)]
impl BatteryService {
    #[characteristic(uuid = characteristic::BATTERY_LEVEL, read, notify)]
    async fn level(&self, req: GattRequest) -> Result<(), AttErrorCode> {
        match req {
            GattRequest::Read { offset, output } => {
                if offset > 0 { return Ok(()); }
                output[0] = self.battery_level;
                Ok(())
            }
            _ => Err(AttErrorCode::WRITE_NOT_PERMITTED)
        }
    }
}
```

The macro goes on the `impl` block, not the struct. The struct is defined normally.

### Implementation

```rust
// In host-macros/src/lib.rs

#[proc_macro_attribute]
pub fn gatt_service(args: TokenStream, input: TokenStream) -> TokenStream {
    let service_args = parse_macro_input!(args as ServiceArgs);
    let impl_block = parse_macro_input!(input as ItemImpl);

    let struct_name = match &*impl_block.self_ty {
        syn::Type::Path(type_path) => {
            type_path.path.segments.last().unwrap().ident.clone()
        }
        _ => {
            return TokenStream::from(
                Error::new_spanned(&impl_block.self_ty, "Expected a struct name")
                    .to_compile_error()
            );
        }
    };

    // Create a dummy struct for the builder (we don't have the real one, but we don't need it)
    let dummy_struct = syn::ItemStruct {
        attrs: Vec::new(),
        vis: syn::Visibility::Inherited,
        struct_token: syn::token::Struct::default(),
        ident: struct_name.clone(),
        generics: syn::Generics::default(),
        fields: syn::Fields::Unit,
        semi_token: None,
    };

    let builder = CallbackServiceBuilder::new(
        dummy_struct,
        service_args.uuid,
        impl_block,
    );

    match builder.build() {
        Ok(tokens) => TokenStream::from(tokens),
        Err(e) => TokenStream::from(e.to_compile_error()),
    }
}
```

## Usage Example

```rust
// examples/apps/src/ble_callback_bas.rs

use trouble_host::prelude::*;

// Define the service struct normally
pub struct BatteryService {
    level: core::sync::atomic::AtomicU8,
}

// Apply the macro to the impl block
#[gatt_service(uuid = service::BATTERY)]
impl BatteryService {
    pub fn new() -> Self {
        Self {
            level: core::sync::atomic::AtomicU8::new(100),
        }
    }

    pub fn set_level(&self, level: u8) {
        self.level.store(level, core::sync::atomic::Ordering::Relaxed);
    }

    /// Battery Level characteristic
    #[descriptor(uuid = descriptors::VALID_RANGE, read, value = [0, 100])]
    #[descriptor(uuid = descriptors::MEASUREMENT_DESCRIPTION, read, value = "Battery Level")]
    #[characteristic(uuid = characteristic::BATTERY_LEVEL, read, notify)]
    async fn level(&self, req: GattRequest) -> Result<(), AttErrorCode> {
        match req {
            GattRequest::Read { offset, output } => {
                if offset > 0 {
                    return Ok(());
                }
                let level = self.level.load(core::sync::atomic::Ordering::Relaxed);
                output[0] = level;
                Ok(())
            }
            GattRequest::Write { .. } => {
                Err(AttErrorCode::WRITE_NOT_PERMITTED)
            }
        }
    }
}

// Usage in main
#[embassy_executor::main]
async fn main(spawner: Spawner) {
    // ... setup ...

    let battery = BatteryService::new();
    let server = AttributeServer::new(&battery);

    loop {
        let advertiser = peripheral.advertise(...).await?;
        let conn = advertiser.accept().await?;
        let conn = conn.with_attribute_server(&server, &peer_state)?;

        // Simulate battery drain
        let mut level = 100;
        loop {
            Timer::after_secs(5).await;
            level = level.saturating_sub(1);
            battery.set_level(level);

            // Notify connected client
            // (would need notification API)

            if level == 0 {
                break;
            }
        }
    }
}
```

## Testing

```rust
// In host-macros/tests/callback_service.rs

#[test]
fn test_callback_service_expands() {
    let input = quote! {
        #[gatt_service(uuid = service::BATTERY)]
        impl BatteryService {
            #[characteristic(uuid = characteristic::BATTERY_LEVEL, read, notify)]
            async fn level(&self, req: GattRequest) -> Result<(), AttErrorCode> {
                Ok(())
            }
        }
    };

    // Test that it expands without errors
    let output = gatt_service(input);

    // Verify generated code contains expected items
    assert!(output.to_string().contains("BatteryServiceAttribute"));
    assert!(output.to_string().contains("battery_service_handles"));
    assert!(output.to_string().contains("impl Attribute for BatteryServiceAttribute"));
}
```

## Migration Path

1. **Phase 1**: Implement the callback macro alongside the existing field-based macro
2. **Phase 2**: Add examples using both styles
3. **Phase 3**: Document when to use each approach
4. **Phase 4**: Consider adding a hybrid macro that supports both syntaxes

This way, users can choose the best approach for their use case:
- Simple characteristics with static values → field-based
- Complex logic, async operations, validation → callback-based
