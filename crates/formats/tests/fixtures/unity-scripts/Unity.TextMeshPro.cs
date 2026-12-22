// The fields of a text component, as a version that Locust never saw could have them.
using UnityEngine;

namespace TMPro
{
    public class TMP_Text : MonoBehaviour
    {
        [SerializeField] protected string m_text;
        [SerializeField] bool m_isRightToLeft;
        [SerializeField] GameObject m_fontAsset;
        string m_unsaved;
    }

    public class TextMeshProUGUI : TMP_Text
    {
        [SerializeField] bool m_hasFontAssetChanged;
        public Vector2 margin;
        string m_havePropertiesChanged;
    }
}
