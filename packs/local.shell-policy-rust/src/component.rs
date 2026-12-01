//! Import-free component ABI for the sealed inspection operation.

wit_bindgen::generate!({ path: "wit", world: "pack" });

struct Policy;

impl Guest for Policy {
    fn invoke(operation_id: String, payload_json: String) -> Result<String, String> {
        crate::invoke(&operation_id, &payload_json).map_err(|error| error.to_string())
    }
}

export!(Policy);
