//! Reads a Swagger 2.0 (OpenAPI 2) document by rewriting it as OpenAPI 3, so the rest of
//! the importer handles one format. Only what the importer uses is carried over:
//! servers, schemas, responses with their media types and examples, and request bodies.

use serde_json::{Map, Value, json};

const JSON: &str = "application/json";
const FORM: &str = "application/x-www-form-urlencoded";
const METHODS: [&str; 7] = ["get", "put", "post", "delete", "patch", "head", "options"];

/// The same document in OpenAPI 3 shape.
pub fn upgrade(spec: &Value) -> Value {
    let produces = media_types(&spec["produces"], JSON);
    let consumes = media_types(&spec["consumes"], JSON);

    let mut paths = Map::new();
    for (path, item) in spec["paths"].as_object().into_iter().flatten() {
        let shared_params = item["parameters"].as_array().cloned().unwrap_or_default();
        let mut new_item = Map::new();
        for method in METHODS {
            let Some(op) = item.get(method) else { continue };
            let produces = op.get("produces").map_or(produces.clone(), |p| media_types(p, JSON));
            let consumes = op.get("consumes").map_or(consumes.clone(), |c| media_types(c, JSON));
            let mut new_op = op.as_object().cloned().unwrap_or_default();

            let responses: Map<String, Value> = op["responses"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(code, r)| (code.clone(), response(r, &produces)))
                .collect();
            new_op.insert("responses".into(), Value::Object(responses));

            let params: Vec<Value> = shared_params
                .iter()
                .chain(op["parameters"].as_array().into_iter().flatten())
                .map(|p| resolve_param(spec, p))
                .collect();
            if let Some(body) = request_body(&params, &consumes) {
                new_op.insert("requestBody".into(), body);
            }
            new_item.insert(method.into(), Value::Object(new_op));
        }
        paths.insert(path.clone(), Value::Object(new_item));
    }

    let responses: Map<String, Value> = spec["responses"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, r)| (name.clone(), response(r, &produces)))
        .collect();

    let mut doc = json!({
        "openapi": "3.0.0",
        "info": spec["info"],
        "paths": paths,
        "components": { "schemas": spec["definitions"], "responses": responses },
    });
    if let Some(url) = server_url(spec) {
        doc["servers"] = json!([{ "url": url }]);
    }
    rewrite_refs(&mut doc);
    doc
}

fn media_types(v: &Value, default: &str) -> Vec<String> {
    let list: Vec<String> = v.as_array().into_iter().flatten().filter_map(|m| m.as_str().map(str::to_string)).collect();
    if list.is_empty() { vec![default.to_string()] } else { list }
}

/// `https://host/basePath` (or just `basePath`) from the 2.0 fields.
fn server_url(spec: &Value) -> Option<String> {
    let base = spec["basePath"].as_str().unwrap_or("");
    match spec["host"].as_str() {
        Some(host) => {
            let scheme = spec["schemes"][0].as_str().unwrap_or("https");
            Some(format!("{scheme}://{host}{base}"))
        }
        None if !base.is_empty() => Some(base.to_string()),
        None => None,
    }
}

/// 2.0 responses hold `schema` and `examples` keyed by media type; 3.0 nests both under `content`.
fn response(r: &Value, produces: &[String]) -> Value {
    if r.get("$ref").is_some() {
        return r.clone();
    }
    let mut out = json!({ "description": r["description"].as_str().unwrap_or("") });
    // 2.0 headers describe their type inline; 3.0 wraps it in `schema`.
    if let Some(headers) = r["headers"].as_object() {
        let wrapped: Map<String, Value> = headers.iter().map(|(k, h)| (k.clone(), json!({ "schema": h }))).collect();
        out["headers"] = Value::Object(wrapped);
    }
    let schema = r.get("schema");
    let examples = r["examples"].as_object();
    if schema.is_none() && examples.is_none() {
        return out;
    }
    let mut content = Map::new();
    let types: Vec<&String> = match examples {
        // Media types that have an example first, so it is the one picked.
        Some(ex) => ex.keys().chain(produces.iter().filter(|p| !ex.contains_key(*p))).collect(),
        None => produces.iter().collect(),
    };
    for mt in types {
        let mut media = Map::new();
        if let Some(s) = schema {
            media.insert("schema".into(), s.clone());
        }
        if let Some(ex) = examples.and_then(|e| e.get(mt)) {
            media.insert("example".into(), ex.clone());
        }
        content.insert(mt.clone(), Value::Object(media));
    }
    out["content"] = Value::Object(content);
    out
}

/// A parameter given as `$ref: '#/parameters/name'` resolved against the document.
fn resolve_param(spec: &Value, p: &Value) -> Value {
    p["$ref"]
        .as_str()
        .and_then(|r| r.strip_prefix("#/parameters/"))
        .and_then(|name| spec["parameters"].get(name.replace("~1", "/").replace("~0", "~")))
        .cloned()
        .unwrap_or_else(|| p.clone())
}

/// The `in: body` parameter, or the `in: formData` ones gathered into an object schema.
fn request_body(params: &[Value], consumes: &[String]) -> Option<Value> {
    if let Some(body) = params.iter().find(|p| p["in"] == "body") {
        let mt = consumes.iter().find(|c| c.contains("json")).unwrap_or(&consumes[0]);
        return Some(json!({
            "required": body["required"].as_bool().unwrap_or(false),
            "content": { mt.clone(): { "schema": body["schema"] } },
        }));
    }
    let form: Vec<&Value> = params.iter().filter(|p| p["in"] == "formData").collect();
    if form.is_empty() {
        return None;
    }
    let mut properties = Map::new();
    let mut required = Vec::new();
    for p in form {
        let Some(name) = p["name"].as_str() else { continue };
        let mut schema = p.as_object().cloned().unwrap_or_default();
        for k in ["name", "in", "required", "description"] {
            schema.remove(k);
        }
        properties.insert(name.to_string(), Value::Object(schema));
        if p["required"] == true {
            required.push(json!(name));
        }
    }
    let schema = json!({ "type": "object", "properties": properties, "required": required });
    Some(json!({ "content": { FORM: { "schema": schema } } }))
}

/// `#/definitions/X` -> `#/components/schemas/X`, `#/responses/X` -> `#/components/responses/X`.
fn rewrite_refs(v: &mut Value) {
    match v {
        Value::Object(m) => {
            if let Some(Value::String(r)) = m.get_mut("$ref") {
                for (old, new) in
                    [("#/definitions/", "#/components/schemas/"), ("#/responses/", "#/components/responses/")]
                {
                    if let Some(rest) = r.strip_prefix(old) {
                        *r = format!("{new}{rest}");
                    }
                }
            }
            m.values_mut().for_each(rewrite_refs);
        }
        Value::Array(a) => a.iter_mut().for_each(rewrite_refs),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refs_are_rewritten_everywhere_else_left_alone() {
        let mut v = json!({
            "a": { "$ref": "#/definitions/X" },
            "b": [{ "items": { "$ref": "#/responses/R" } }],
            "c": { "$ref": "#/components/schemas/Y" },
            "d": { "$ref": "other.yaml#/definitions/Z" },
            "e": { "$ref": 5 },
        });
        rewrite_refs(&mut v);
        assert_eq!(v["a"]["$ref"], "#/components/schemas/X");
        assert_eq!(v["b"][0]["items"]["$ref"], "#/components/responses/R");
        assert_eq!(v["c"]["$ref"], "#/components/schemas/Y");
        assert_eq!(v["d"]["$ref"], "other.yaml#/definitions/Z", "only local refs");
        assert_eq!(v["e"]["$ref"], 5);
    }

    #[test]
    fn escaped_parameter_names() {
        let spec = json!({ "parameters": { "a/b~c": { "in": "body" } } });
        assert_eq!(resolve_param(&spec, &json!({ "$ref": "#/parameters/a~1b~0c" }))["in"], "body");
        assert_eq!(resolve_param(&spec, &json!({ "$ref": "#/parameters/none" }))["$ref"], "#/parameters/none");
    }

    #[test]
    fn body_parameter_prefers_a_json_type() {
        let body =
            request_body(&[json!({ "in": "body", "schema": {} })], &["text/xml".into(), "application/json".into()])
                .unwrap();
        assert!(body["content"].get("application/json").is_some());
        let body = request_body(&[json!({ "in": "body", "schema": {} })], &["text/xml".into()]).unwrap();
        assert!(body["content"].get("text/xml").is_some());
        assert!(request_body(&[json!({ "in": "query" })], &[JSON.into()]).is_none());
    }

    #[test]
    fn form_fields_become_an_object() {
        let params = [
            json!({ "name": "a", "in": "formData", "type": "integer", "required": true, "description": "x" }),
            json!({ "name": "b", "in": "formData", "type": "string" }),
        ];
        let body = request_body(&params, &[JSON.into()]).unwrap();
        let schema = &body["content"][FORM]["schema"];
        assert_eq!(schema["properties"]["a"], json!({ "type": "integer" }));
        assert_eq!(schema["required"], json!(["a"]));
    }
}
